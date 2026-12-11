use localsavefile::{localsavefile, LocalSaveFileCommon, LocalSaveFilePersistent};
use rodio::{Player as Sink, Source};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::num::NonZero;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::{collections::VecDeque, env, time};
use stream_download::source::SourceStream;
use stream_download::storage::temp::{TempStorageProvider, TempStorageReader};
use stream_download::storage::StorageProvider;
use stream_download::{Settings, StreamDownload, StreamPhase, StreamState};
use tempfile::NamedTempFile;
use tokio::sync::mpsc::Sender;
use tracing::{debug, warn};
use url::Url;

struct FinishedSource<S: Source<Item = f32>> {
    inner: S,
    tx: Sender<TrackFinished>,
    segment_id: Arc<AtomicU64>,
    track_id: Option<u32>,
    eof_stamp: Arc<Mutex<EofStamp>>,
    finished_events: Arc<Mutex<VecDeque<TrackFinished>>>,
    retired: Arc<Mutex<bool>>,
    finished_notified: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EofStamp {
    pub request_revision: u64,
    pub seek_pending_revision: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct TrackFinished {
    pub source_id: u64,
    pub track_id: Option<u32>,
    pub request_revision: u64,
    pub emitted_during_seek: bool,
    pub seek_state_revision: u64,
}

impl<S: Source<Item = f32>> Iterator for FinishedSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if *self.retired.lock().unwrap() {
            return None;
        }
        let res = self.inner.next();
        if res.is_none() && !self.finished_notified {
            self.finished_notified = true;
            publish_finished_event(
                &self.eof_stamp,
                &self.retired,
                &self.finished_events,
                &self.tx,
                self.segment_id.load(Ordering::SeqCst),
                self.track_id,
                || {},
            );
        }
        res
    }
}

/// Publish while holding both the freshness stamp and retirement fence until
/// the durable record is queued. Lock order is stamp -> retirement -> events.
/// Handoff takes the stamp before retiring the old source, so either this
/// publication finishes first and is drained by handoff, or retirement wins
/// and suppresses this notification.
fn publish_finished_event(
    eof_stamp: &Mutex<EofStamp>,
    retired: &Mutex<bool>,
    finished_events: &Mutex<VecDeque<TrackFinished>>,
    tx: &Sender<TrackFinished>,
    source_id: u64,
    track_id: Option<u32>,
    before_enqueue: impl FnOnce(),
) -> bool {
    let stamp = eof_stamp.lock().unwrap();
    let retired = retired.lock().unwrap();
    if *retired {
        return false;
    }
    before_enqueue();
    let seek_state_revision = stamp.seek_pending_revision;
    let finished = TrackFinished {
        source_id,
        track_id,
        request_revision: stamp.request_revision,
        emitted_during_seek: seek_state_revision != 0,
        seek_state_revision,
    };
    finished_events.lock().unwrap().push_back(finished);
    // The queue is authoritative. The bounded channel is only a wake-up
    // signal, so a full channel cannot lose an EOF.
    let _ = tx.try_send(finished);
    drop(retired);
    drop(stamp);
    true
}

impl<S: Source<Item = f32>> Source for FinishedSource<S> {
    fn channels(&self) -> NonZero<u16> {
        self.inner.channels()
    }

    fn sample_rate(&self) -> NonZero<u32> {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<time::Duration> {
        self.inner.total_duration()
    }

    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn try_seek(&mut self, position: time::Duration) -> Result<(), rodio::source::SeekError> {
        self.inner.try_seek(position)?;
        advance_segment_id(&self.segment_id);
        self.finished_notified = false;
        Ok(())
    }
}

fn advance_segment_id(segment_id: &AtomicU64) -> u64 {
    segment_id
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            current.checked_add(1)
        })
        .expect("playback segment identity exhausted")
        + 1
}

fn commit_new_segment_id(current_source_id: &mut u64) -> u64 {
    *current_source_id = current_source_id
        .checked_add(1)
        .expect("playback segment identity exhausted");
    *current_source_id
}

use crate::bandmix::discovery::Entry;
use crate::settings::master_volume_gain;

static NEXT_STEM_AUDIO_ID: AtomicU64 = AtomicU64::new(1);

struct StemAudioInner {
    id: u64,
    tempfile: Arc<NamedTempFile>,
    capture_active: AtomicBool,
    verified_len: AtomicU64,
    expected_len: OnceLock<u64>,
    rejected_complete_logged: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct StemAudio {
    inner: Arc<StemAudioInner>,
}

impl PartialEq for StemAudio {
    fn eq(&self, other: &Self) -> bool {
        self.inner.id == other.inner.id && Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for StemAudio {}

impl std::fmt::Debug for StemAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StemAudio")
            .field("id", &self.inner.id)
            .field("verified_len", &self.content_len())
            .finish()
    }
}

impl StemAudio {
    fn new_pending(tempfile: Arc<NamedTempFile>, capture_active: bool) -> Self {
        let id = NEXT_STEM_AUDIO_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .expect("stem audio identity exhausted");
        Self {
            inner: Arc::new(StemAudioInner {
                id,
                tempfile,
                capture_active: AtomicBool::new(capture_active),
                verified_len: AtomicU64::new(0),
                expected_len: OnceLock::new(),
                rejected_complete_logged: AtomicBool::new(false),
            }),
        }
    }

    fn set_expected_len(&self, len: u64) {
        let _ = self.inner.expected_len.set(len);
    }

    fn known_or_verified_len(&self) -> Option<u64> {
        self.content_len()
            .or_else(|| self.inner.expected_len.get().copied())
    }

    #[cfg(test)]
    pub(crate) fn from_completed_fixture(bytes: &[u8]) -> io::Result<Self> {
        let mut temp = NamedTempFile::new()?;
        temp.write_all(bytes)?;
        temp.flush()?;
        let stem = Self::new_pending(Arc::new(temp), true);
        let len = bytes.len() as u64;
        if let Some(verified) = verified_complete_len(Some(len), true, len, &(0..len)) {
            stem.inner.verified_len.store(verified, Ordering::Release);
        }
        Ok(stem)
    }

    #[cfg(test)]
    pub(crate) fn stream_id(&self) -> u64 {
        self.inner.id
    }

    pub(crate) fn content_len(&self) -> Option<u64> {
        if !self.inner.capture_active.load(Ordering::Acquire) {
            return None;
        }
        let len = self.inner.verified_len.load(Ordering::Acquire);
        (len > 0).then_some(len)
    }

    pub(crate) fn open(&self) -> Option<File> {
        self.content_len()?;
        match self.inner.tempfile.reopen() {
            Ok(file) => Some(file),
            Err(error) => {
                warn!(
                    operation = "stem_audio_reopen_failed",
                    stem_audio_id = self.inner.id,
                    error = %error,
                    "Failed to reopen verified stem cache file"
                );
                None
            }
        }
    }

    fn record_progress(&self, content_length: Option<u64>, state: &StreamState) {
        if !self.inner.capture_active.load(Ordering::Acquire) {
            return;
        }
        if let Some(len) = verified_complete_len(
            content_length,
            matches!(state.phase, StreamPhase::Complete),
            state.current_position,
            &state.current_chunk,
        ) {
            if self
                .inner
                .verified_len
                .compare_exchange(0, len, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                debug!(
                    operation = "stem_audio_verified",
                    stem_audio_id = self.inner.id,
                    verified_len = len,
                    content_length = ?content_length,
                    "Verified completed stem audio cache"
                );
            }
        } else if matches!(state.phase, StreamPhase::Complete)
            && !self
                .inner
                .rejected_complete_logged
                .swap(true, Ordering::AcqRel)
        {
            debug!(
                operation = "stem_audio_complete_rejected",
                stem_audio_id = self.inner.id,
                content_length = ?content_length,
                current_position = state.current_position,
                chunk_start = state.current_chunk.start,
                chunk_end = state.current_chunk.end,
                "Rejected incomplete or misaligned stem audio completion"
            );
        }
    }
}

fn verified_complete_len(
    content_length: Option<u64>,
    phase_complete: bool,
    current_position: u64,
    current_chunk: &Range<u64>,
) -> Option<u64> {
    if !phase_complete {
        return None;
    }
    match content_length {
        Some(0) => None,
        Some(len) => {
            if current_position > 0 && current_position <= len && *current_chunk == (0..len) {
                Some(len)
            } else {
                None
            }
        }
        None => {
            if current_position > 0 && *current_chunk == (0..current_position) {
                Some(current_position)
            } else {
                None
            }
        }
    }
}

struct SharedTempStorageProvider {
    tempfile: Arc<NamedTempFile>,
    stem_audio: StemAudio,
}

enum PlaybackStorageProvider {
    Shared(SharedTempStorageProvider),
    Fallback(TempStorageProvider),
}

enum PlaybackStorageReader {
    Shared {
        reader: BufReader<File>,
        _tempfile: Arc<NamedTempFile>,
    },
    Fallback(TempStorageReader),
}

impl std::fmt::Debug for PlaybackStorageReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shared { .. } => f
                .debug_struct("SharedTempStorageReader")
                .finish_non_exhaustive(),
            Self::Fallback(_) => f
                .debug_struct("FallbackTempStorageReader")
                .finish_non_exhaustive(),
        }
    }
}

impl Read for PlaybackStorageReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Shared { reader, .. } => reader.read(buf),
            Self::Fallback(reader) => reader.read(buf),
        }
    }
}

impl Seek for PlaybackStorageReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Shared { reader, .. } => reader.seek(position),
            Self::Fallback(reader) => reader.seek(position),
        }
    }
}

enum PlaybackStorageWriter {
    Shared {
        writer: File,
        _tempfile: Arc<NamedTempFile>,
    },
    Fallback(File),
}

impl Write for PlaybackStorageWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Shared { writer, .. } => writer.write(buf),
            Self::Fallback(writer) => writer.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Shared { writer, .. } => writer.flush(),
            Self::Fallback(writer) => writer.flush(),
        }
    }
}

impl Seek for PlaybackStorageWriter {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Shared { writer, .. } => writer.seek(position),
            Self::Fallback(writer) => writer.seek(position),
        }
    }
}

impl StorageProvider for PlaybackStorageProvider {
    type Reader = PlaybackStorageReader;
    type Writer = PlaybackStorageWriter;

    fn into_reader_writer(
        self,
        content_length: Option<u64>,
    ) -> io::Result<(Self::Reader, Self::Writer)> {
        match self {
            Self::Shared(shared) => match (shared.tempfile.reopen(), shared.tempfile.reopen()) {
                (Ok(reader_file), Ok(writer_file)) => {
                    shared
                        .stem_audio
                        .inner
                        .capture_active
                        .store(true, Ordering::Release);
                    Ok((
                        PlaybackStorageReader::Shared {
                            reader: BufReader::new(reader_file),
                            _tempfile: Arc::clone(&shared.tempfile),
                        },
                        PlaybackStorageWriter::Shared {
                            writer: writer_file,
                            _tempfile: shared.tempfile,
                        },
                    ))
                }
                (Err(error), _) | (_, Err(error)) => {
                    warn!(
                        operation = "stem_audio_handshake_failed",
                        stem_audio_id = shared.stem_audio.inner.id,
                        error = %error,
                        "Failed to reopen shared stem temp file; continuing playback without stem capture"
                    );
                    let (reader, writer) =
                        TempStorageProvider::new().into_reader_writer(content_length)?;
                    Ok((
                        PlaybackStorageReader::Fallback(reader),
                        PlaybackStorageWriter::Fallback(writer),
                    ))
                }
            },
            Self::Fallback(provider) => {
                let (reader, writer) = provider.into_reader_writer(content_length)?;
                Ok((
                    PlaybackStorageReader::Fallback(reader),
                    PlaybackStorageWriter::Fallback(writer),
                ))
            }
        }
    }
}

pub struct PreparedTrack {
    pub request_id: u64,
    pub track: Entry,
    pub track_id: Option<u32>,
    pub source: Box<dyn Source<Item = f32> + Send>,
    pub duration: Option<time::Duration>,
    /// Logical track position at which this source begins. Rodio's Sink position
    /// measures elapsed time since append, not the source's pre-seek position.
    pub logical_start_position: time::Duration,
    pub(crate) stem_audio: Option<StemAudio>,
}

impl PreparedTrack {
    /// Seek an uncommitted source and record its absolute logical start only
    /// when the decoder accepts the seek. If duration is known, clamp to it;
    /// for unknown duration the requested target is the best available value.
    pub fn apply_prepared_seek(
        &mut self,
        target: time::Duration,
    ) -> Result<(), rodio::source::SeekError> {
        let target = self
            .duration
            .map_or(target, |duration| target.min(duration));
        self.source.try_seek(target)?;
        self.logical_start_position = target;
        Ok(())
    }
}

#[localsavefile(persist = true, version = 0, name = "player_cache")]
struct PlayerCache {
    url: String,
    position: time::Duration,
}

const LEGACY_PLAYER_CACHE_FILENAME: &str = "bandmix.bandmix.stream.playercache.bin";

impl PlayerCache {
    fn state_directory() -> std::io::Result<std::path::PathBuf> {
        crate::temp::trial_root()
            .map(|root| Ok(root.join("data")))
            .unwrap_or_else(Self::get_dir_path)
    }

    fn canonical_path() -> std::io::Result<std::path::PathBuf> {
        Ok(Self::state_directory()?.join("player_cache.bin"))
    }

    #[cfg_attr(test, allow(dead_code))]
    fn load_from_paths(
        canonical_path: &std::path::Path,
        legacy_path: &std::path::Path,
    ) -> (Self, bool) {
        let loaded = crate::persistent_files::load_savefile_cache::<Self>(
            canonical_path,
            Some(legacy_path),
            Self::get_version(),
            "player cache",
        );
        (loaded.value, loaded.persistence_enabled)
    }

    #[cfg_attr(test, allow(dead_code))]
    fn load_default() -> (Self, bool) {
        let directory = match Self::state_directory() {
            Ok(directory) => directory,
            Err(error) => {
                warn!(error = %error, "Failed to locate player cache directory");
                return (Self::default(), false);
            }
        };
        let legacy_path = directory.join(LEGACY_PLAYER_CACHE_FILENAME);
        let canonical_path = directory.join("player_cache.bin");
        Self::load_from_paths(&canonical_path, &legacy_path)
    }
}

pub struct Player {
    pub sink: Sink,
    pub sink_generation: u64,
    stream_lease: Option<crate::audio_manager::StreamLease>,
    master_volume: u8,
    migration_suspended: bool,
    dead: Arc<AtomicBool>,
    last_url: Url,
    current_track: Option<Entry>,
    current_track_id: Option<u32>,
    seek_back: bool,
    cache: PlayerCache,
    cache_persistence: bool,
    duration: Option<time::Duration>,
    track_finished_tx: Option<Sender<TrackFinished>>,
    current_source_id: u64,
    eof_stamp: Arc<Mutex<EofStamp>>,
    finished_events: Arc<Mutex<VecDeque<TrackFinished>>>,
    logical_start_position: time::Duration,
    current_retirement: Option<Arc<Mutex<bool>>>,
    current_stem_audio: Option<StemAudio>,
    reactive: Option<Arc<crate::reactive::Bus>>,
}

static STREAM_CLIENT: LazyLock<crate::http_client::WreqStreamClient> =
    LazyLock::new(crate::http_client::build_stream_client);
static DEFAULT_URL: LazyLock<Url> =
    LazyLock::new(|| Url::parse("https://example.net").expect("Failed to create default URL"));

impl Player {
    pub fn new_with_output(
        sink: Sink,
        sink_generation: u64,
        stream_lease: Option<crate::audio_manager::StreamLease>,
        master_volume: u8,
        seek_back: bool,
    ) -> anyhow::Result<Player> {
        #[cfg(test)]
        let (cache, cache_persistence) = (PlayerCache::default(), false);
        #[cfg(not(test))]
        let (cache, cache_persistence) = PlayerCache::load_default();
        let mut player =
            Self::with_cache(sink, sink_generation, seek_back, cache, cache_persistence)?;
        player.stream_lease = stream_lease;
        player.set_master_volume(master_volume);
        Ok(player)
    }

    fn with_cache(
        sink: Sink,
        sink_generation: u64,
        seek_back: bool,
        cache: PlayerCache,
        cache_persistence: bool,
    ) -> anyhow::Result<Player> {
        let dead = Arc::new(AtomicBool::new(false));

        Ok(Player {
            sink,
            sink_generation,
            stream_lease: None,
            master_volume: crate::settings::MASTER_VOLUME_MAX,
            migration_suspended: false,
            dead,
            last_url: DEFAULT_URL.clone(),
            current_track: None,
            current_track_id: None,
            seek_back,
            cache,
            cache_persistence,
            duration: None,
            track_finished_tx: None,
            current_source_id: 0,
            eof_stamp: Arc::new(Mutex::new(EofStamp::default())),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            logical_start_position: time::Duration::ZERO,
            current_retirement: None,
            current_stem_audio: None,
            reactive: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn test_player(sink: Sink, seek_back: bool) -> Player {
        Player::with_cache(sink, 0, seek_back, PlayerCache::default(), false).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn test_player_with_track(sink: Sink, seek_back: bool, track: Entry) -> Player {
        let mut player = Self::test_player(sink, seek_back);
        player.current_track = Some(track);
        player.current_track_id = None;
        player
    }

    /// Validate metadata before an output candidate is accepted. Once accepted,
    /// output replacement only performs infallible player-state operations.
    pub fn validate_prepared_track(prepared: &PreparedTrack) -> anyhow::Result<Url> {
        Ok(Url::parse(&prepared.track.url)?)
    }

    pub fn set_master_volume(&mut self, volume: u8) {
        self.master_volume = volume.min(crate::settings::MASTER_VOLUME_MAX);
        self.sink.set_volume(master_volume_gain(self.master_volume));
    }

    pub fn replace_output(
        &mut self,
        new_sink: Sink,
        generation: u64,
        lease: crate::audio_manager::StreamLease,
        prepared: Option<(PreparedTrack, Url)>,
        intent_playing: bool,
        volume: u8,
    ) -> (Sink, Option<crate::audio_manager::StreamLease>) {
        let volume = volume.min(crate::settings::MASTER_VOLUME_MAX);
        new_sink.set_volume(master_volume_gain(volume));
        new_sink.pause();
        let mut new_sink = Some(new_sink);
        if let Some((prepared, url)) = prepared {
            self.commit_output_track_to_sink(new_sink.as_ref().unwrap(), prepared, url);
        }
        let old_sink = std::mem::replace(&mut self.sink, new_sink.take().unwrap());
        old_sink.stop();
        self.sink_generation = generation;
        let old_lease = self.stream_lease.replace(lease);
        self.master_volume = volume.min(crate::settings::MASTER_VOLUME_MAX);
        self.migration_suspended = false;
        if intent_playing {
            self.sink.play();
        } else {
            self.sink.pause();
        }
        (old_sink, old_lease)
    }

    fn select_committed_stem_audio(
        &self,
        prepared_track_id: Option<u32>,
        prepared_url: &Url,
        prepared_stem_audio: Option<StemAudio>,
    ) -> Option<StemAudio> {
        let Some(prev) = self.current_stem_audio.as_ref() else {
            return prepared_stem_audio;
        };
        let Some(prev_len) = prev.content_len() else {
            return prepared_stem_audio;
        };
        let Some(prev_track_id) = self.current_track_id else {
            return prepared_stem_audio;
        };
        if prepared_track_id != Some(prev_track_id) || &self.last_url != prepared_url {
            return prepared_stem_audio;
        }
        if let Some(new_len) = prepared_stem_audio
            .as_ref()
            .and_then(StemAudio::known_or_verified_len)
        {
            if new_len != prev_len {
                return prepared_stem_audio;
            }
        }
        Some(prev.clone())
    }

    fn begin_commit(
        &mut self,
        prepared: PreparedTrack,
        url: Url,
    ) -> (FinishedSource<Box<dyn Source<Item = f32> + Send>>, String) {
        let url_string = Self::url_remove_query(&url);
        if let Some(retired) = &self.current_retirement {
            *retired.lock().unwrap() = true;
        }
        let committed_stem_audio =
            self.select_committed_stem_audio(prepared.track_id, &url, prepared.stem_audio);
        self.last_url = url;
        self.current_track = Some(prepared.track);
        self.current_track_id = prepared.track_id;
        self.duration = prepared.duration;
        self.logical_start_position = prepared.logical_start_position;
        self.current_stem_audio = committed_stem_audio;
        commit_new_segment_id(&mut self.current_source_id);
        let segment_id = Arc::new(AtomicU64::new(self.current_source_id));
        let source = FinishedSource {
            inner: prepared.source,
            tx: self
                .track_finished_tx
                .clone()
                .expect("Finished tx must be set"),
            segment_id,
            track_id: prepared.track_id,
            eof_stamp: Arc::clone(&self.eof_stamp),
            finished_events: Arc::clone(&self.finished_events),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        };
        self.current_retirement = Some(Arc::clone(&source.retired));
        (source, url_string)
    }

    fn commit_output_track_to_sink(&mut self, sink: &Sink, prepared: PreparedTrack, url: Url) {
        let (source, url_string) = self.begin_commit(prepared, url);
        self.append_source(sink, source);
        self.cache.url = url_string;
        self.cache.position = self.logical_start_position;
    }

    pub fn persist_output_cache(&mut self) {
        self.save_cache();
    }

    pub(crate) fn set_reactive_bus(&mut self, bus: Arc<crate::reactive::Bus>) {
        self.reactive = Some(bus);
    }

    fn append_source(
        &self,
        sink: &Sink,
        source: FinishedSource<Box<dyn Source<Item = f32> + Send>>,
    ) {
        if let Some(bus) = &self.reactive {
            let id = Arc::clone(&source.segment_id);
            sink.append(crate::reactive::TappedSource::new(
                source,
                Arc::clone(bus),
                id,
                self.logical_start_position,
            ));
        } else {
            sink.append(source);
        }
    }

    pub fn set_finished_tx(&mut self, tx: Sender<TrackFinished>) {
        self.track_finished_tx = Some(tx);
    }

    pub fn set_eof_stamp(&mut self, eof_stamp: Arc<Mutex<EofStamp>>) {
        self.eof_stamp = eof_stamp;
    }

    pub fn take_finished_events(&self) -> Vec<TrackFinished> {
        self.finished_events.lock().unwrap().drain(..).collect()
    }

    pub fn enable_caching() {
        LazyLock::force(&STREAM_CLIENT);
    }

    fn url_remove_query(url: &Url) -> String {
        let mut url_base = url.clone();
        url_base.set_query(None);
        url_base.to_string()
    }

    pub async fn prepare_track_with_id(
        entry: Entry,
        track_id: Option<u32>,
        request_id: u64,
    ) -> anyhow::Result<PreparedTrack> {
        Self::prepare_track_with_permit(entry, track_id, request_id, None).await
    }

    pub async fn prepare_track_with_permit(
        entry: Entry,
        track_id: Option<u32>,
        request_id: u64,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> anyhow::Result<PreparedTrack> {
        debug!(operation = "track_prepare_start", request_revision = request_id, track_id = ?track_id, "Preparing track");
        let log_failure = |phase: &'static str, elapsed_ms: u64| {
            warn!(operation = "track_prepare_failed", phase, elapsed_ms, request_revision = request_id, track_id = ?track_id, "Track preparation failed");
        };
        let url = Url::parse(&entry.url).inspect_err(|_| log_failure("parse_url", 0))?;

        let reader_setup_started_at = time::Instant::now();
        let (storage_provider, stem_audio) = match NamedTempFile::new() {
            Ok(tempfile) => {
                let tempfile = Arc::new(tempfile);
                let stem_audio = StemAudio::new_pending(Arc::clone(&tempfile), false);
                (
                    PlaybackStorageProvider::Shared(SharedTempStorageProvider {
                        tempfile,
                        stem_audio: stem_audio.clone(),
                    }),
                    Some(stem_audio),
                )
            }
            Err(error) => {
                warn!(
                    operation = "stem_audio_tempfile_failed",
                    request_revision = request_id,
                    track_id = ?track_id,
                    error = %error,
                    "Failed to allocate shared stem temp file; continuing playback without stem capture"
                );
                (
                    PlaybackStorageProvider::Fallback(TempStorageProvider::new()),
                    None,
                )
            }
        };
        let mut settings = Settings::default();
        if let Some(stem_audio_callback) = stem_audio.clone() {
            settings = settings.on_progress(
                move |stream: &stream_download::http::HttpStream<
                    crate::http_client::WreqStreamClient,
                >,
                      state,
                      _cancel| {
                    stem_audio_callback.record_progress(stream.content_length(), &state);
                },
            );
        }
        let max_retries = crate::http_client::default_max_retries();
        let mut attempt = 0u32;
        let stream = loop {
            match stream_download::http::HttpStream::new(STREAM_CLIENT.clone(), url.clone()).await {
                Ok(stream) => break stream,
                Err(err) => {
                    let (status, headers, retryable_transport) = match &err {
                        stream_download::http::HttpStreamError::ResponseFailure(fetch_err) => (
                            Some(fetch_err.status()),
                            Some(fetch_err.headers().clone()),
                            false,
                        ),
                        stream_download::http::HttpStreamError::FetchFailure(stream_err) => (
                            stream_err.status(),
                            stream_err.headers().cloned(),
                            stream_err.is_retryable_transport(),
                        ),
                    };
                    if attempt < max_retries {
                        if let Some(delay) = crate::http_client::stream_retry_delay(
                            status,
                            headers.as_ref(),
                            attempt,
                            retryable_transport,
                        ) {
                            attempt += 1;
                            warn!(
                                attempt,
                                delay_ms = delay.as_millis() as u64,
                                status = ?status,
                                "Retrying stream open after transient failure"
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    log_failure(
                        "reader_setup",
                        reader_setup_started_at.elapsed().as_millis() as u64,
                    );
                    let detail = match &err {
                        stream_download::http::HttpStreamError::ResponseFailure(fetch_err) => {
                            format!("HTTP {}", fetch_err.status())
                        }
                        stream_download::http::HttpStreamError::FetchFailure(stream_err) => {
                            stream_err.to_string()
                        }
                    };
                    return Err(anyhow::anyhow!("Failed to open audio stream: {detail}"));
                }
            }
        };
        let reader_result = StreamDownload::from_stream(stream, storage_provider, settings).await;
        let reader_setup_elapsed_ms = reader_setup_started_at.elapsed().as_millis() as u64;
        let reader = reader_result.inspect_err(|_| {
            log_failure("reader_setup", reader_setup_elapsed_ms);
        })?;

        let byte_len = reader.content_length();
        if let (Some(stem), Some(len)) = (&stem_audio, byte_len) {
            stem.set_expected_len(len);
        }

        debug!(operation = "track_reader_ready", request_revision = request_id, track_id = ?track_id, reader_setup_elapsed_ms, "Decoding track");
        let decoder_join_started_at = time::Instant::now();
        let (decode_result, decoder_worker_elapsed_ms, decoder_build_elapsed_ms) =
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let worker_started_at = time::Instant::now();
                let mut builder = rodio::Decoder::builder()
                    .with_data(reader)
                    .with_seekable(true);
                if let Some(len) = byte_len {
                    builder = builder.with_byte_len(len);
                }
                let build_started_at = time::Instant::now();
                let decode_result = builder.build();
                (
                    decode_result,
                    worker_started_at.elapsed().as_millis() as u64,
                    build_started_at.elapsed().as_millis() as u64,
                )
            })
            .await
            .inspect_err(|_| {
                log_failure(
                    "decoder_join",
                    decoder_join_started_at.elapsed().as_millis() as u64,
                );
            })?;
        let decoder_join_elapsed_ms = decoder_join_started_at.elapsed().as_millis() as u64;
        let decode = decode_result.inspect_err(|_| {
            log_failure("decoder_build", decoder_build_elapsed_ms);
        })?;

        let duration = decode.total_duration();
        debug!(
            operation = "track_prepare_complete",
            request_revision = request_id,
            track_id = ?track_id,
            reader_setup_elapsed_ms,
            decoder_join_elapsed_ms,
            decoder_worker_elapsed_ms,
            decoder_build_elapsed_ms,
            "Prepared track"
        );

        Ok(PreparedTrack {
            request_id,
            track: entry,
            track_id,
            source: Box::new(decode),
            duration,
            logical_start_position: time::Duration::ZERO,
            stem_audio,
        })
    }

    pub fn cached_restore_target(&self, url_str: &str) -> Option<time::Duration> {
        if !self.seek_back {
            return None;
        }
        let url = Url::parse(url_str).ok()?;
        if self.cache.url == Self::url_remove_query(&url)
            && self.cache.position != time::Duration::default()
        {
            Some(self.cache.position)
        } else {
            None
        }
    }

    pub fn commit_prepared_track(
        &mut self,
        prepared: PreparedTrack,
        cached_seek: bool,
        reset_to_zero: bool,
    ) -> anyhow::Result<()> {
        let cached_restore = cached_seek
            && self.seek_back
            && self.cache.url == Self::url_remove_query(&Url::parse(&prepared.track.url)?);
        let preserve_cache = cached_restore && !reset_to_zero;
        self.commit_prepared_track_with_seek(prepared, preserve_cache, |cache, prepared| {
            if reset_to_zero {
                // Reset-to-zero follows the same best-effort contract.
                Ok(prepared.apply_prepared_seek(time::Duration::ZERO).is_ok())
            } else if cached_restore && cache.position != time::Duration::default() {
                if prepared.logical_start_position == cache.position {
                    Ok(true)
                } else {
                    // Cache restoration is best-effort. A decoder that cannot seek
                    // still commits at its initial position and resets the cache.
                    Ok(prepared.apply_prepared_seek(cache.position).is_ok())
                }
            } else {
                Ok(false)
            }
        })
    }

    fn commit_prepared_track_with_seek(
        &mut self,
        mut prepared: PreparedTrack,
        preserve_cache_on_seek: bool,
        apply_seek_to_uncommitted: impl FnOnce(&PlayerCache, &mut PreparedTrack) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        let url = Url::parse(&prepared.track.url)?;
        let request_revision = prepared.request_id;
        let track_id = prepared.track_id;
        debug!(request_revision, track_id = ?track_id, "Committing track");

        let seek_succeeded = apply_seek_to_uncommitted(&self.cache, &mut prepared)?;
        let cached_restore_succeeded = preserve_cache_on_seek && seek_succeeded;
        let (source, url_string) = self.begin_commit(prepared, url);
        self.append_source(&self.sink, source);

        debug!(
            operation = "track_source_committed",
            request_revision,
            track_id = ?track_id,
            source_id = self.current_source_id,
            "New source committed"
        );

        self.cache.position = self.logical_start_position;
        if !cached_restore_succeeded {
            self.cache.url = url_string;
            self.save_cache();
        }

        Ok(())
    }

    #[cfg(test)]
    fn commit_prepared_track_using(
        &mut self,
        mut prepared: PreparedTrack,
        seek_before_append: impl FnOnce(&mut PreparedTrack) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        seek_before_append(&mut prepared)?;
        self.commit_prepared_track_with_seek(prepared, false, |_, prepared| {
            Ok(prepared.logical_start_position != time::Duration::ZERO)
        })
    }

    fn save_cache(&mut self) {
        if !self.cache_persistence {
            return;
        }
        let canonical_path = match self.cache.get_metadata_mut().path.clone() {
            Some(path) => path,
            None => match PlayerCache::canonical_path() {
                Ok(path) => path,
                Err(error) => {
                    warn!(error = %error, "Failed to locate player cache directory");
                    return;
                }
            },
        };
        if let Err(error) = crate::persistent_files::save_savefile_cache(
            &canonical_path,
            &self.cache,
            PlayerCache::get_version(),
        ) {
            warn!(
                path = %canonical_path.display(),
                error = %error,
                "Failed to save player cache"
            );
        }
    }

    pub fn save_position(&mut self) -> bool {
        if self.seek_back {
            let pos = self.position();
            if self.cache.position != pos {
                self.cache.position = pos;
                self.save_cache();
                return true;
            }
        }
        false
    }

    pub fn play(&self) {
        debug!("Player::play called");
        if !self.migration_suspended {
            self.sink.play()
        }
    }

    pub fn pause(&self) {
        debug!("Player::pause called");
        self.sink.pause()
    }

    pub fn suspend_for_output_migration(&mut self) {
        self.migration_suspended = true;
        self.sink.pause();
    }

    pub fn release_output_migration(&mut self, intent_playing: bool) {
        self.migration_suspended = false;
        if intent_playing {
            self.sink.play();
        } else {
            self.sink.pause();
        }
    }

    pub fn clear_output_migration_suspension(&mut self) {
        self.migration_suspended = false;
    }

    pub fn output_migration_suspended(&self) -> bool {
        self.migration_suspended
    }

    pub fn stop(&self) {
        self.sink.stop()
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub fn is_paused(&self) -> bool {
        self.sink.is_paused()
    }

    pub fn empty(&self) -> bool {
        self.sink.empty()
    }

    pub fn position(&self) -> time::Duration {
        let elapsed = self.sink.get_pos();
        let logical = self.logical_start_position.saturating_add(elapsed);
        self.duration
            .map_or(logical, |duration| logical.min(duration))
    }

    pub fn duration(&self) -> Option<time::Duration> {
        self.duration
    }

    pub fn current_source_id(&self) -> u64 {
        self.current_source_id
    }

    pub(crate) fn current_stem_audio(&self) -> Option<StemAudio> {
        self.current_stem_audio.clone()
    }

    pub fn current_track_entry(&self) -> Option<Entry> {
        self.current_track.clone()
    }

    pub fn current_track_id(&self) -> Option<u32> {
        self.current_track_id
    }

    pub fn current_track_selection(&self) -> Option<(Entry, u32)> {
        Some((self.current_track.clone()?, self.current_track_id?))
    }

    #[cfg(test)]
    pub fn set_current_track_id_for_test(&mut self, track_id: u32) {
        self.current_track_id = Some(track_id);
    }

    #[cfg(test)]
    pub fn set_current_track_entry_for_test(&mut self, track: Entry) {
        self.current_track = Some(track);
    }

    pub fn invalidate_source(&mut self) {
        if let Some(retired) = &self.current_retirement {
            *retired.lock().unwrap() = true;
        }
        self.current_stem_audio = None;
        self.current_source_id = self
            .current_source_id
            .checked_add(1)
            .expect("playback segment identity exhausted");
    }
}

#[cfg(test)]
mod segment_tests {
    use super::*;
    use rodio::source::SeekError;
    use std::fs;
    use tempfile::tempdir;
    use tracing_subscriber::prelude::*;

    fn old_generated_cache_name() -> String {
        let module_path = module_path!()
            .strip_suffix("::segment_tests")
            .expect("test module path includes segment_tests");
        let mut name =
            module_path.replace("::", ".") + "." + &localsavefile::sanitize("PlayerCache");
        name.make_ascii_lowercase();
        name.retain(|character| !character.is_whitespace());
        localsavefile::sanitize(name)
    }

    #[test]
    fn player_cache_filename_migration_preserves_payload_and_legacy_file() {
        assert_eq!(
            old_generated_cache_name(),
            "bandmix.bandmix.stream.playercache"
        );
        assert_eq!(PlayerCache::get_struct_name(), "player_cache");
        assert_eq!(PlayerCache::get_version(), 0);

        let directory = tempdir().unwrap();
        let legacy_path = directory.path().join(LEGACY_PLAYER_CACHE_FILENAME);
        let canonical_path = directory.path().join("player_cache.bin");
        let original = PlayerCache {
            url: "https://bandcamp.com/track/legacy".into(),
            position: time::Duration::from_secs(137),
            ..PlayerCache::default()
        };
        original.save_file(legacy_path.to_str().unwrap()).unwrap();
        let original_bytes = fs::read(&legacy_path).unwrap();

        crate::persistent_files::copy_legacy_if_missing(&legacy_path, &canonical_path).unwrap();
        let mut loaded = PlayerCache::default();
        loaded.load_file(canonical_path.to_str().unwrap()).unwrap();
        assert_eq!(loaded.url, original.url);
        assert_eq!(loaded.position, original.position);
        loaded.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        loaded.url = "https://bandcamp.com/track/canonical".into();
        loaded.save().unwrap();

        assert_ne!(fs::read(&canonical_path).unwrap(), original_bytes);
        assert_eq!(fs::read(&legacy_path).unwrap(), original_bytes);
    }

    #[test]
    fn player_cache_atomic_save_rotates_recovers_and_handles_contention() {
        let directory = tempdir().unwrap();
        let legacy_path = directory.path().join(LEGACY_PLAYER_CACHE_FILENAME);
        let canonical_path = directory.path().join("player_cache.bin");
        let backup_path = crate::persistent_files::backup_path(&canonical_path);

        // Previously-written LocalSaveFileCommon format loads through PlayerCache::load_from_paths.
        let legacy_cache = PlayerCache {
            url: "https://bandcamp.com/track/legacy-format".into(),
            position: time::Duration::from_secs(45),
            ..PlayerCache::default()
        };
        legacy_cache
            .save_file(legacy_path.to_str().unwrap())
            .unwrap();
        let legacy_bytes = fs::read(&legacy_path).unwrap();

        let (mut loaded, persistence) = PlayerCache::load_from_paths(&canonical_path, &legacy_path);
        assert!(persistence);
        assert_eq!(loaded.url, legacy_cache.url);
        assert_eq!(loaded.position, legacy_cache.position);
        assert!(!canonical_path.exists());
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);

        // Save via Player::save_cache using isolated tempdir path override.
        loaded.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        let mut player = Player::with_cache(Sink::new().0, 0, true, loaded, true).unwrap();
        player.persist_output_cache();
        assert!(player
            .cache
            .__place_localsavefile_above_any_derives
            .file
            .is_none());
        let first_bytes = fs::read(&canonical_path).unwrap();
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);

        // Readable by LocalSaveFileCommon::load_file.
        let mut via_common = PlayerCache::default();
        via_common
            .load_file(canonical_path.to_str().unwrap())
            .unwrap();
        assert_eq!(via_common.url, legacy_cache.url);
        assert_eq!(via_common.position, time::Duration::from_secs(45));

        // Second save rotates first_bytes to .bin.bak.
        player.cache.url = "https://bandcamp.com/track/second".into();
        player.cache.position = time::Duration::from_secs(90);
        player.persist_output_cache();
        let second_bytes = fs::read(&canonical_path).unwrap();
        assert_ne!(second_bytes, first_bytes);
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);

        // Contended lock preserves existing canonical and backup bytes without hanging.
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(crate::persistent_files::lock_path(&canonical_path))
            .unwrap();
        lock_file.try_lock().unwrap();
        player.cache.url = "https://bandcamp.com/track/contended".into();
        player.persist_output_cache();
        assert_eq!(fs::read(&canonical_path).unwrap(), second_bytes);
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);
        drop(lock_file);

        // Corrupt canonical recovers backup (not legacy) and preserves good backup on save.
        fs::write(&canonical_path, b"corrupt-player-cache").unwrap();
        let (mut recovered, recovered_persistence) =
            PlayerCache::load_from_paths(&canonical_path, &legacy_path);
        assert!(recovered_persistence);
        assert_eq!(recovered.url, legacy_cache.url);
        assert_eq!(recovered.position, time::Duration::from_secs(45));

        recovered.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        recovered.url = "https://bandcamp.com/track/healed".into();
        let mut healed_player =
            Player::with_cache(Sink::new().0, 0, true, recovered, true).unwrap();
        healed_player.persist_output_cache();
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
    }

    struct Samples {
        values: std::vec::IntoIter<f32>,
        seek_succeeds: bool,
    }

    impl Iterator for Samples {
        type Item = f32;

        fn next(&mut self) -> Option<Self::Item> {
            self.values.next()
        }
    }

    impl Source for Samples {
        fn channels(&self) -> NonZero<u16> {
            NonZero::new(1).unwrap()
        }
        fn sample_rate(&self) -> NonZero<u32> {
            NonZero::new(44_100).unwrap()
        }
        fn total_duration(&self) -> Option<time::Duration> {
            None
        }
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn try_seek(&mut self, _: time::Duration) -> Result<(), SeekError> {
            if self.seek_succeeds {
                Ok(())
            } else {
                Err(SeekError::NotSupported {
                    underlying_source: "test",
                })
            }
        }
    }

    struct GatedEof {
        reached: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Iterator for GatedEof {
        type Item = f32;

        fn next(&mut self) -> Option<Self::Item> {
            self.reached.send(()).unwrap();
            self.release.recv().unwrap();
            None
        }
    }

    impl Source for GatedEof {
        fn channels(&self) -> NonZero<u16> {
            NonZero::new(1).unwrap()
        }
        fn sample_rate(&self) -> NonZero<u32> {
            NonZero::new(44_100).unwrap()
        }
        fn total_duration(&self) -> Option<time::Duration> {
            None
        }
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn try_seek(&mut self, _: time::Duration) -> Result<(), SeekError> {
            Err(SeekError::NotSupported {
                underlying_source: "gated test source",
            })
        }
    }

    fn sample_source(segment_id: Arc<AtomicU64>, seek_succeeds: bool) -> FinishedSource<Samples> {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        FinishedSource {
            inner: Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds,
            },
            tx,
            segment_id,
            track_id: None,
            eof_stamp: Arc::new(Mutex::new(EofStamp {
                request_revision: 1,
                ..EofStamp::default()
            })),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        }
    }

    #[tokio::test]
    async fn eof_keeps_emitted_segment_and_revision_across_later_seek() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let segment_id = Arc::new(AtomicU64::new(4));
        let mut source = FinishedSource {
            inner: Samples {
                values: vec![].into_iter(),
                seek_succeeds: true,
            },
            tx,
            segment_id: Arc::clone(&segment_id),
            track_id: Some(42),
            eof_stamp: Arc::new(Mutex::new(EofStamp {
                request_revision: 8,
                ..EofStamp::default()
            })),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        };
        assert!(source.next().is_none());
        let old = rx.try_recv().unwrap();
        assert_eq!((old.source_id, old.request_revision), (4, 8));
        assert_eq!(old.track_id, Some(42));
        source.try_seek(time::Duration::ZERO).unwrap();
        assert_eq!(segment_id.load(Ordering::SeqCst), 5);
        assert!(!source.finished_notified);
        assert_eq!((old.source_id, old.request_revision), (4, 8));
        source.next();
        let next = rx.try_recv().unwrap();
        assert_eq!((next.source_id, next.request_revision), (5, 8));
        assert_eq!(next.track_id, Some(42));
    }

    #[test]
    fn eof_carries_track_id_distinct_from_segment_id() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut source = FinishedSource {
            inner: Samples {
                values: vec![].into_iter(),
                seek_succeeds: true,
            },
            tx,
            segment_id: Arc::new(AtomicU64::new(77)),
            track_id: Some(42),
            eof_stamp: Arc::new(Mutex::new(EofStamp::default())),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        };
        assert!(source.next().is_none());
        let finished = rx.try_recv().unwrap();
        assert_eq!(finished.source_id, 77);
        assert_eq!(finished.track_id, Some(42));
    }

    #[test]
    fn eof_emission_records_pending_seek_window() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let pending = Arc::new(AtomicU64::new(12));
        let mut source = FinishedSource {
            inner: Samples {
                values: vec![].into_iter(),
                seek_succeeds: true,
            },
            tx,
            segment_id: Arc::new(AtomicU64::new(5)),
            track_id: None,
            eof_stamp: Arc::new(Mutex::new(EofStamp {
                request_revision: 12,
                seek_pending_revision: 12,
            })),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        };
        source.next();
        let finished = rx.try_recv().unwrap();
        assert!(finished.emitted_during_seek);
        assert_eq!(finished.request_revision, 12);
        pending.store(0, Ordering::SeqCst);
        assert!(finished.emitted_during_seek);
        assert_eq!(pending.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn full_notification_channel_does_not_lose_durable_eof() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(TrackFinished {
            source_id: 99,
            track_id: None,
            request_revision: 99,
            emitted_during_seek: false,
            seek_state_revision: 0,
        })
        .unwrap();
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let mut source = FinishedSource {
            inner: Samples {
                values: vec![].into_iter(),
                seek_succeeds: true,
            },
            tx,
            segment_id: Arc::new(AtomicU64::new(5)),
            track_id: None,
            eof_stamp: Arc::new(Mutex::new(EofStamp {
                request_revision: 12,
                ..EofStamp::default()
            })),
            finished_events: Arc::clone(&events),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        };
        assert!(source.next().is_none());
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(events.lock().unwrap()[0].source_id, 5);
        assert_eq!(rx.try_recv().unwrap().source_id, 99);
    }

    #[tokio::test]
    async fn direct_successful_seek_advances_wrapper_token_and_player_segment() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let segment_id = Arc::new(AtomicU64::new(12));
        let mut source = FinishedSource {
            inner: Samples {
                values: vec![].into_iter(),
                seek_succeeds: true,
            },
            tx,
            segment_id: Arc::clone(&segment_id),
            track_id: None,
            eof_stamp: Arc::new(Mutex::new(EofStamp {
                request_revision: 5,
                ..EofStamp::default()
            })),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: false,
        };
        source.next();
        let before_seek_eof = rx.try_recv().unwrap();
        assert_eq!(before_seek_eof.source_id, 12);
        source.try_seek(time::Duration::ZERO).unwrap();
        assert_eq!(segment_id.load(Ordering::SeqCst), 13);
        assert!(!source.finished_notified);
    }

    #[test]
    fn failed_wrapper_seek_preserves_segment_and_eof_latch() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let segment_id = Arc::new(AtomicU64::new(2));
        let mut source = FinishedSource {
            inner: Samples {
                values: vec![].into_iter(),
                seek_succeeds: false,
            },
            tx,
            segment_id: Arc::clone(&segment_id),
            track_id: None,
            eof_stamp: Arc::new(Mutex::new(EofStamp::default())),
            finished_events: Arc::new(Mutex::new(VecDeque::new())),
            retired: Arc::new(Mutex::new(false)),
            finished_notified: true,
        };
        assert!(source.try_seek(time::Duration::ZERO).is_err());
        assert_eq!(segment_id.load(Ordering::SeqCst), 2);
        assert!(source.finished_notified);
    }

    #[test]
    fn prepared_replacement_seek_isolated_from_active_segment() {
        let old_segment = Arc::new(AtomicU64::new(8));
        let mut old_source = sample_source(Arc::clone(&old_segment), true);
        let target = time::Duration::from_secs(4);
        let new_segment = Arc::new(AtomicU64::new(9));
        let mut new_source = sample_source(new_segment.clone(), true);
        assert!(new_source.try_seek(target).is_ok());
        assert_eq!(new_segment.load(Ordering::SeqCst), 10);
        assert_eq!(old_segment.load(Ordering::SeqCst), 8);
        assert!(old_source.try_seek(target).is_ok());
        assert_eq!(old_segment.load(Ordering::SeqCst), 9);
        assert_ne!(
            old_segment.load(Ordering::SeqCst),
            new_segment.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn commit_path_seeks_replacement_before_append_without_writing_sink_order() {
        let (sink, _queue_output) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let mut prepared_seek_calls = 0;
        let prepared = PreparedTrack {
            request_id: 2,
            track_id: None,
            track: Entry {
                url: "https://example.com/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player
            .commit_prepared_track_using(prepared, |prepared| {
                // Production seam executes Source::try_seek on the uncommitted
                // decoder, not Sink::try_seek, which cannot carry order identity.
                prepared_seek_calls += 1;
                prepared
                    .apply_prepared_seek(time::Duration::from_secs(6))
                    .map_err(|error| anyhow::anyhow!("prepared test seek failed: {error:?}"))?;
                Ok(true)
            })
            .unwrap();
        assert_eq!(prepared_seek_calls, 1);
        assert_eq!(player.current_source_id(), 1);
        assert_eq!(player.position(), time::Duration::from_secs(6));
        assert!(!player.empty());
    }

    #[test]
    fn prepared_source_seek_sets_logical_position_while_sink_position_starts_at_zero() {
        let (sink, mut output) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let mut prepared = PreparedTrack {
            request_id: 40,
            track_id: None,
            track: Entry {
                url: "https://seek.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(rodio::buffer::SamplesBuffer::new(
                NonZero::new(1).unwrap(),
                NonZero::new(44_100).unwrap(),
                vec![0.0; 44_100],
            )),
            duration: Some(time::Duration::from_secs(1)),
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        prepared
            .apply_prepared_seek(time::Duration::from_millis(500))
            .unwrap();
        player
            .commit_prepared_track(prepared, false, false)
            .unwrap();
        assert_eq!(player.sink.get_pos(), time::Duration::ZERO);
        assert_eq!(player.position(), time::Duration::from_millis(500));
        for _ in 0..512 {
            let _ = output.next();
        }
        assert!(player.sink.get_pos() > time::Duration::ZERO);
        assert!(player.position() > time::Duration::from_millis(500));
        assert!(player.save_position());
        assert_eq!(player.cache.position, player.position());
    }

    #[test]
    fn successful_prepared_seek_clamps_known_duration_and_failure_keeps_offset() {
        let mut prepared = PreparedTrack {
            request_id: 41,
            track_id: None,
            track: Entry::default(),
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: Some(time::Duration::from_secs(4)),
            logical_start_position: time::Duration::from_secs(2),
            stem_audio: None,
        };
        prepared
            .apply_prepared_seek(time::Duration::from_secs(9))
            .unwrap();
        assert_eq!(
            prepared.logical_start_position,
            time::Duration::from_secs(4)
        );

        let mut failed = PreparedTrack {
            request_id: 42,
            track_id: None,
            track: Entry::default(),
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: false,
            }),
            duration: Some(time::Duration::from_secs(9)),
            logical_start_position: time::Duration::from_secs(3),
            stem_audio: None,
        };
        assert!(failed
            .apply_prepared_seek(time::Duration::from_secs(7))
            .is_err());
        assert_eq!(failed.logical_start_position, time::Duration::from_secs(3));
    }

    #[test]
    fn save_position_persists_logical_offset_instead_of_sink_elapsed() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.logical_start_position = time::Duration::from_secs(8);
        player.duration = Some(time::Duration::from_secs(10));
        player.cache.position = time::Duration::ZERO;

        assert!(player.save_position());
        assert_eq!(player.sink.get_pos(), time::Duration::ZERO);
        assert_eq!(player.cache.position, time::Duration::from_secs(8));
    }

    #[test]
    fn test_player_save_position_updates_memory_without_opening_persistent_cache() {
        let mut player = Player::test_player(Sink::new().0, true);
        player.logical_start_position = time::Duration::from_secs(13);

        assert!(!player.cache_persistence);
        assert!(player.save_position());
        assert_eq!(player.cache.position, time::Duration::from_secs(13));
        assert!(player
            .cache
            .__place_localsavefile_above_any_derives
            .file
            .is_none());
        assert!(player
            .cache
            .__place_localsavefile_above_any_derives
            .path
            .is_none());
    }

    #[test]
    fn output_replacement_retains_new_lease_and_applies_volume_and_intent() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.logical_start_position = time::Duration::from_secs(12);
        let new_lease = crate::audio_manager::StreamLease::fake();
        let retained_lease = new_lease.clone();
        let (new_sink, _) = Sink::new();

        let (old_sink, old_lease) = player.replace_output(new_sink, 7, new_lease, None, false, 35);

        assert_eq!(player.sink_generation, 7);
        assert_eq!(player.position(), time::Duration::from_secs(12));
        assert!(player.is_paused());
        assert_eq!(player.sink.volume(), master_volume_gain(35));
        assert!(retained_lease.strong_count() >= 2);
        drop(old_sink);
        drop(old_lease);

        player.play();
        assert!(!player.is_paused());
    }

    #[test]
    fn migration_suspension_prevents_play_from_resuming_old_sink() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.suspend_for_output_migration();
        player.play();
        assert!(player.is_paused());
        player.release_output_migration(false);
        assert!(player.is_paused());
    }

    #[test]
    fn finished_event_publication_is_ordered_with_retirement_and_queue_drain() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        player.set_finished_tx(tx.clone());
        let stamp = Arc::new(Mutex::new(EofStamp {
            request_revision: 7,
            ..EofStamp::default()
        }));
        player.set_eof_stamp(Arc::clone(&stamp));
        let old = PreparedTrack {
            request_id: 7,
            track_id: None,
            track: Entry {
                url: "https://old.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player.commit_prepared_track(old, false, false).unwrap();
        let retired = Arc::clone(player.current_retirement.as_ref().unwrap());
        let events = Arc::clone(&player.finished_events);
        let (stamped_tx, stamped_rx) = std::sync::mpsc::channel();
        let (enqueue_tx, enqueue_rx) = std::sync::mpsc::channel();
        let thread_stamp = Arc::clone(&stamp);
        let thread_retired = Arc::clone(&retired);
        let thread_events = Arc::clone(&events);
        let thread_tx = tx.clone();
        let thread = std::thread::spawn(move || {
            publish_finished_event(
                &thread_stamp,
                &thread_retired,
                &thread_events,
                &thread_tx,
                12,
                None,
                || {
                    stamped_tx.send(()).unwrap();
                    enqueue_rx.recv().unwrap();
                },
            )
        });
        stamped_rx
            .recv_timeout(time::Duration::from_secs(2))
            .unwrap();

        // The final handoff transaction takes stamp before retiring the old
        // source. It blocks until the producer's durable queue insert completes.
        let commit_stamp = Arc::clone(&stamp);
        let (commit_started_tx, commit_started_rx) = std::sync::mpsc::channel();
        let commit = std::thread::spawn(move || {
            commit_started_tx.send(()).unwrap();
            let _stamp = commit_stamp.lock().unwrap();
            let drained = player.take_finished_events();
            let replacement = PreparedTrack {
                request_id: 8,
                track_id: None,
                track: Entry {
                    url: "https://replacement.example/audio".into(),
                    ..Entry::default()
                },
                source: Box::new(Samples {
                    values: vec![0.25].into_iter(),
                    seek_succeeds: true,
                }),
                duration: None,
                logical_start_position: time::Duration::ZERO,
                stem_audio: None,
            };
            let (new_sink, _) = Sink::new();
            let url = Player::validate_prepared_track(&replacement).unwrap();
            let retired = Arc::clone(player.current_retirement.as_ref().unwrap());
            let (old_sink, old_lease) = player.replace_output(
                new_sink,
                2,
                crate::audio_manager::StreamLease::fake(),
                Some((replacement, url)),
                true,
                100,
            );
            drop(_stamp);
            drop(old_sink);
            drop(old_lease);
            player.persist_output_cache();
            (drained, player, retired)
        });
        commit_started_rx
            .recv_timeout(time::Duration::from_secs(2))
            .unwrap();
        enqueue_tx.send(()).unwrap();

        assert!(thread.join().unwrap());
        let (drained, _player, committed_retirement) = commit.join().unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].source_id, 12);
        assert_eq!(rx.try_recv().unwrap().source_id, 12);

        assert!(Arc::ptr_eq(&committed_retirement, &retired));
        let after_retirement =
            publish_finished_event(&stamp, &retired, &events, &tx, 13, None, || {});
        assert!(!after_retirement);
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn replacement_retires_old_source_without_skipping_replacement() {
        let (sink, output) = Sink::new();
        let mut output = output;
        let mut player = Player::test_player(sink, false);
        let (finished_tx, mut finished_rx) = tokio::sync::mpsc::channel(4);
        player.set_finished_tx(finished_tx);
        let stamp = Arc::clone(&player.eof_stamp);
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let old = PreparedTrack {
            request_id: 1,
            track_id: None,
            track: Entry {
                url: "https://old.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(GatedEof {
                reached: reached_tx,
                release: release_rx,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player.commit_prepared_track(old, false, false).unwrap();

        let (first_sample_tx, first_sample_rx) = std::sync::mpsc::channel();
        let output_thread = std::thread::spawn(move || {
            first_sample_tx.send(output.next()).unwrap();
            output
        });
        reached_rx
            .recv_timeout(time::Duration::from_secs(2))
            .unwrap();
        let eof_stamp = stamp.lock().unwrap();
        release_tx.send(()).unwrap();

        // This is the former hard-seek commit lock order: EOF is blocked on
        // the stamp while replacement append/retirement happens.
        let replacement = PreparedTrack {
            request_id: 2,
            track_id: None,
            track: Entry {
                url: "https://replacement.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![0.25, 0.5, 0.75].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player
            .commit_prepared_track(replacement, false, false)
            .unwrap();
        drop(eof_stamp);
        let mut output = output_thread.join().unwrap();
        let first_replacement_sample = first_sample_rx.recv().unwrap();

        let mut replacement_samples = first_replacement_sample.into_iter().collect::<Vec<_>>();
        for _ in 0..32 {
            if let Some(sample) = output.next() {
                replacement_samples.push(sample);
            }
            if player
                .finished_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.source_id == 2)
            {
                break;
            }
        }
        assert!(replacement_samples.contains(&0.25));
        assert!(replacement_samples.contains(&0.5));
        assert!(replacement_samples.contains(&0.75));
        let events = player.take_finished_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source_id, 2);
        assert_eq!(finished_rx.try_recv().unwrap().source_id, 2);
    }

    #[test]
    fn cache_restore_commit_preserves_cached_position() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.cache.url = "https://cached.example/audio".into();
        player.cache.position = time::Duration::from_secs(24);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let prepared = PreparedTrack {
            request_id: 3,
            track_id: None,
            track: Entry {
                url: "https://cached.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player.commit_prepared_track(prepared, true, false).unwrap();
        assert_eq!(player.cache.url, "https://cached.example/audio");
        assert_eq!(player.cache.position, time::Duration::from_secs(24));
        assert_eq!(player.position(), time::Duration::from_secs(24));
    }

    #[test]
    fn preparation_and_source_logs_use_ids_not_urls() {
        use crate::log_buffer::{test_capture_guard, BufferLayer, LogBuffer};

        let _guard = test_capture_guard();
        let buffer = LogBuffer::new();
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(buffer.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            let malformed = Entry {
                url: "not-a-url?token=diagnostic-sentinel".into(),
                ..Entry::default()
            };
            assert!(runtime
                .block_on(Player::prepare_track_with_id(malformed, Some(42), 7))
                .is_err());

            let (sink, _output) = Sink::new();
            let mut player = Player::test_player(sink, false);
            player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
            player
                .commit_prepared_track(
                    PreparedTrack {
                        request_id: 7,
                        track_id: Some(42),
                        track: Entry {
                            url: "https://example.test/audio?token=diagnostic-sentinel".into(),
                            ..Entry::default()
                        },
                        source: Box::new(rodio::source::Empty::new()),
                        duration: None,
                        logical_start_position: time::Duration::ZERO,
                        stem_audio: None,
                    },
                    false,
                    false,
                )
                .unwrap();
        });
        let lines = buffer.recent(20);
        assert!(lines
            .iter()
            .all(|line| !line.contains("diagnostic-sentinel")));
        for operation in ["track_prepare_failed", "track_source_committed"] {
            assert!(lines.iter().any(|line| line.contains(operation)
                && line.contains("request_revision=7")
                && line.contains("track_id=Some(42)")));
        }
    }

    #[test]
    fn cached_restore_seek_failure_commits_zero_logical_offset() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.cache.url = "https://cached.example/audio".into();
        player.cache.position = time::Duration::from_secs(24);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let prepared = PreparedTrack {
            request_id: 43,
            track_id: None,
            track: Entry {
                url: "https://cached.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: false,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player.commit_prepared_track(prepared, true, false).unwrap();
        assert_eq!(player.logical_start_position, time::Duration::ZERO);
        assert_eq!(player.cache.position, time::Duration::ZERO);
        assert_eq!(player.position(), time::Duration::ZERO);
    }

    #[test]
    fn reset_to_zero_commits_new_cache_url_and_zero_position() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        player.cache.url = "https://old.example/track".into();
        player.cache.position = time::Duration::from_secs(83);
        let prepared = PreparedTrack {
            request_id: 9,
            track_id: None,
            track: Entry {
                url: "https://new.example/track".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: Some(time::Duration::from_secs(30)),
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player
            .commit_prepared_track_using(prepared, |prepared| {
                prepared
                    .apply_prepared_seek(time::Duration::ZERO)
                    .map_err(|error| anyhow::anyhow!("reset test seek failed: {error:?}"))?;
                Ok(true)
            })
            .unwrap();
        assert_eq!(player.cache.url, "https://new.example/track");
        assert_eq!(player.cache.position, time::Duration::ZERO);
        assert_eq!(player.duration(), Some(time::Duration::from_secs(30)));
        assert_eq!(player.position(), time::Duration::ZERO);
    }

    #[test]
    fn failed_best_effort_reset_commits_new_url_at_zero() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        player.cache.url = "https://old.example/track".into();
        player.cache.position = time::Duration::from_secs(83);
        let prepared = PreparedTrack {
            request_id: 11,
            track_id: None,
            track: Entry {
                url: "https://new.example/track".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: false,
            }),
            duration: Some(time::Duration::from_secs(30)),
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        player.commit_prepared_track(prepared, false, true).unwrap();
        assert_eq!(player.cache.url, "https://new.example/track");
        assert_eq!(player.cache.position, time::Duration::ZERO);
        assert_eq!(player.duration(), Some(time::Duration::from_secs(30)));
        assert_eq!(player.position(), time::Duration::ZERO);
    }

    #[test]
    fn failed_preappend_seek_preserves_active_player_metadata_and_identity() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, true);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        player.last_url = Url::parse("https://old.example/track").unwrap();
        player.duration = Some(time::Duration::from_secs(41));
        player.cache.url = "https://old.example/track".into();
        player.cache.position = time::Duration::from_secs(17);
        let before_id = player.current_source_id();
        let before_url = player.last_url.clone();
        let before_duration = player.duration();
        let before_cache = (player.cache.url.clone(), player.cache.position);
        let prepared = PreparedTrack {
            request_id: 10,
            track_id: None,
            track: Entry {
                url: "https://replacement.example/track".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: false,
            }),
            duration: Some(time::Duration::from_secs(12)),
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        let result = player.commit_prepared_track_using(prepared, |prepared| {
            prepared
                .apply_prepared_seek(time::Duration::from_secs(3))
                .map_err(|error| anyhow::anyhow!("replacement seek failed: {error:?}"))?;
            Ok(true)
        });
        assert!(result.is_err());
        assert_eq!(player.current_source_id(), before_id);
        assert_eq!(player.last_url, before_url);
        assert_eq!(player.duration(), before_duration);
        assert_eq!(player.logical_start_position, time::Duration::ZERO);
        assert_eq!(
            (player.cache.url.clone(), player.cache.position),
            before_cache
        );
        assert!(player.empty());
    }

    #[test]
    fn prepared_source_seek_failure_does_not_change_active_source_segment() {
        let active_segment = Arc::new(AtomicU64::new(8));
        let mut active = sample_source(Arc::clone(&active_segment), true);
        let prepared_segment = Arc::new(AtomicU64::new(0));
        let mut prepared = sample_source(Arc::clone(&prepared_segment), false);
        assert!(prepared.try_seek(time::Duration::from_secs(3)).is_err());
        assert_eq!(active_segment.load(Ordering::SeqCst), 8);
        assert_eq!(prepared_segment.load(Ordering::SeqCst), 0);
        assert_eq!(active.next(), Some(1.0));
    }

    #[test]
    fn non_cached_commit_sets_cache_position_to_logical_start() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let mut prepared = PreparedTrack {
            request_id: 100,
            track_id: None,
            track: Entry {
                url: "https://test.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };
        prepared
            .apply_prepared_seek(time::Duration::from_secs(10))
            .unwrap();

        player
            .commit_prepared_track(prepared, false, false)
            .unwrap();

        assert_eq!(player.logical_start_position, time::Duration::from_secs(10));
        assert_eq!(player.cache.position, time::Duration::from_secs(10));
    }

    #[test]
    fn callback_rejection_prevents_state_mutation() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let before_url = player.last_url.clone();
        let before_id = player.current_source_id();

        let prepared = PreparedTrack {
            request_id: 101,
            track_id: None,
            track: Entry {
                url: "https://fail.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: None,
        };

        let result = player
            .commit_prepared_track_using(prepared, |_| Err(anyhow::anyhow!("callback failed")));

        assert!(result.is_err());
        assert_eq!(player.last_url, before_url);
        assert_eq!(player.current_source_id(), before_id);
    }

    #[test]
    fn reset_to_zero_sets_logical_position_and_cache_to_zero() {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        player.cache.position = time::Duration::from_secs(100);

        let prepared = PreparedTrack {
            request_id: 102,
            track_id: None,
            track: Entry {
                url: "https://reset.example/audio".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::from_secs(50),
            stem_audio: None,
        };

        player.commit_prepared_track(prepared, false, true).unwrap();

        assert_eq!(player.logical_start_position, time::Duration::ZERO);
        assert_eq!(player.cache.position, time::Duration::ZERO);
    }

    #[test]
    fn stem_audio_range_validation_covers_known_unknown_zero_and_misaligned() {
        // Known positive length: full range passes at end or gap-fill internal position.
        assert_eq!(
            verified_complete_len(Some(1024), true, 1024, &(0..1024)),
            Some(1024)
        );
        assert_eq!(
            verified_complete_len(Some(1024), true, 512, &(0..1024)),
            Some(1024)
        );

        // Non-complete phases (e.g. Prefetching with false 0..len after seek) never verify.
        assert_eq!(
            verified_complete_len(Some(1024), false, 1024, &(0..1024)),
            None
        );
        assert_eq!(verified_complete_len(None, false, 2048, &(0..2048)), None);

        // Zero-byte known or unknown streams never verify.
        assert_eq!(verified_complete_len(Some(0), true, 0, &(0..0)), None);
        assert_eq!(verified_complete_len(None, true, 0, &(0..0)), None);
        assert_eq!(verified_complete_len(Some(1024), true, 0, &(0..1024)), None);

        // Misaligned or partial known-length ranges never verify.
        assert_eq!(
            verified_complete_len(Some(1024), true, 1025, &(0..1024)),
            None
        );
        assert_eq!(
            verified_complete_len(Some(1024), true, 1024, &(1..1024)),
            None
        );
        assert_eq!(
            verified_complete_len(Some(1024), true, 1024, &(0..1023)),
            None
        );
        assert_eq!(
            verified_complete_len(Some(1024), true, 1024, &(0..1025)),
            None
        );

        // Unknown length requires positive position and contiguous 0..position.
        assert_eq!(
            verified_complete_len(None, true, 2048, &(0..2048)),
            Some(2048)
        );
        assert_eq!(verified_complete_len(None, true, 2048, &(16..2048)), None);
        assert_eq!(verified_complete_len(None, true, 2048, &(0..2047)), None);
        assert_eq!(verified_complete_len(None, true, 2048, &(0..2049)), None);
    }

    #[test]
    fn stem_audio_reopen_gives_independent_cursors_and_exact_identity() {
        let mut temp = NamedTempFile::new().unwrap();
        let payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        temp.write_all(&payload).unwrap();
        temp.flush().unwrap();
        let shared = Arc::new(temp);

        let dormant = StemAudio::new_pending(Arc::clone(&shared), false);
        assert!(dormant.content_len().is_none());
        assert!(dormant.open().is_none());

        let stem = StemAudio::new_pending(Arc::clone(&shared), true);
        let other = StemAudio::new_pending(Arc::clone(&shared), true);
        assert_eq!(stem, stem.clone());
        assert_eq!(stem.stream_id(), stem.clone().stream_id());
        assert_ne!(stem, other);
        assert!(stem.content_len().is_none());
        assert!(stem.open().is_none());

        let len =
            verified_complete_len(Some(payload.len() as u64), true, 4096, &(0..4096)).unwrap();
        stem.inner.verified_len.store(len, Ordering::Release);
        assert_eq!(stem.content_len(), Some(4096));

        let mut handle_a = stem.open().unwrap();
        let mut handle_b = stem.open().unwrap();
        handle_a.seek(SeekFrom::Start(128)).unwrap();
        let mut buf_a = [0u8; 32];
        handle_a.read_exact(&mut buf_a).unwrap();
        assert_eq!(&buf_a, &payload[128..160]);

        let mut buf_b = [0u8; 32];
        handle_b.read_exact(&mut buf_b).unwrap();
        assert_eq!(&buf_b, &payload[0..32]);

        let fixture = StemAudio::from_completed_fixture(&payload[..512]).unwrap();
        assert_eq!(fixture.content_len(), Some(512));
        let mut fixture_read = Vec::new();
        fixture
            .open()
            .unwrap()
            .read_to_end(&mut fixture_read)
            .unwrap();
        assert_eq!(fixture_read, payload[..512]);

        let empty_fixture = StemAudio::from_completed_fixture(&[]).unwrap();
        assert!(empty_fixture.content_len().is_none());
        assert!(empty_fixture.open().is_none());
    }

    #[test]
    fn player_stem_audio_commits_on_normal_seek_and_output_switch_and_clears_on_invalidate() {
        let temp1 = Arc::new(NamedTempFile::new().unwrap());
        let stem1 = StemAudio::new_pending(Arc::clone(&temp1), true);
        stem1.inner.verified_len.store(128, Ordering::Release);

        let temp2 = Arc::new(NamedTempFile::new().unwrap());
        let stem2 = StemAudio::new_pending(Arc::clone(&temp2), true);
        stem2.inner.verified_len.store(256, Ordering::Release);

        let temp3 = Arc::new(NamedTempFile::new().unwrap());
        let stem3 = StemAudio::new_pending(Arc::clone(&temp3), true);
        stem3.inner.verified_len.store(512, Ordering::Release);

        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        assert!(player.current_stem_audio().is_none());

        // Dropped/uncommitted prepared track never publishes to player.
        let discarded = PreparedTrack {
            request_id: 1,
            track_id: Some(1),
            track: Entry {
                url: "https://example.test/discarded".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: Some(stem1.clone()),
        };
        drop(discarded);
        assert!(player.current_stem_audio().is_none());

        // Normal commit publishes stem1.
        let prepared1 = PreparedTrack {
            request_id: 2,
            track_id: Some(2),
            track: Entry {
                url: "https://example.test/track1".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: Some(stem1.clone()),
        };
        player
            .commit_prepared_track(prepared1, false, false)
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(stem1.clone()));

        // Failed seek commit preserves existing stem1.
        let failed_seek = PreparedTrack {
            request_id: 3,
            track_id: Some(3),
            track: Entry {
                url: "https://example.test/fail".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: false,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: Some(stem2.clone()),
        };
        assert!(player
            .commit_prepared_track_using(failed_seek, |prepared| {
                prepared
                    .apply_prepared_seek(time::Duration::from_secs(5))
                    .map_err(|error| anyhow::anyhow!("seek failed: {error:?}"))?;
                Ok(true)
            })
            .is_err());
        assert_eq!(player.current_stem_audio(), Some(stem1));

        // Accepted seek commit publishes stem2.
        let prepared2 = PreparedTrack {
            request_id: 4,
            track_id: Some(4),
            track: Entry {
                url: "https://example.test/track2".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: Some(stem2.clone()),
        };
        player
            .commit_prepared_track_using(prepared2, |prepared| {
                prepared
                    .apply_prepared_seek(time::Duration::from_secs(4))
                    .map_err(|error| anyhow::anyhow!("seek failed: {error:?}"))?;
                Ok(true)
            })
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(stem2.clone()));

        // Output switch without replacement preserves stem2.
        let (sink2, _) = Sink::new();
        let (_old_sink, _old_lease) = player.replace_output(
            sink2,
            2,
            crate::audio_manager::StreamLease::fake(),
            None,
            false,
            100,
        );
        assert_eq!(player.current_stem_audio(), Some(stem2));

        // Output switch with replacement publishes stem3.
        let replacement = PreparedTrack {
            request_id: 5,
            track_id: Some(5),
            track: Entry {
                url: "https://example.test/track3".into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![1.0].into_iter(),
                seek_succeeds: true,
            }),
            duration: None,
            logical_start_position: time::Duration::ZERO,
            stem_audio: Some(stem3.clone()),
        };
        let url = Player::validate_prepared_track(&replacement).unwrap();
        let (sink3, _) = Sink::new();
        let (_old_sink, _old_lease) = player.replace_output(
            sink3,
            3,
            crate::audio_manager::StreamLease::fake(),
            Some((replacement, url)),
            false,
            100,
        );
        assert_eq!(player.current_stem_audio(), Some(stem3.clone()));

        // Invalidate clears Player ownership while retaining valid caller clone.
        player.invalidate_source();
        assert!(player.current_stem_audio().is_none());
        assert_eq!(stem3.content_len(), Some(512));
    }

    async fn spawn_test_http_server(
        payload: Vec<u8>,
        known_length: bool,
        stall_after_bytes: Option<usize>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let payload = payload.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let mut req_len = 0;
                    loop {
                        let Ok(n) = socket.read(&mut req_buf[req_len..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        req_len += n;
                        if req_buf[..req_len].windows(4).any(|w| w == b"\r\n\r\n")
                            || req_len == req_buf.len()
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&req_buf[..req_len]);
                    let range = req.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if !name.eq_ignore_ascii_case("range") {
                            return None;
                        }
                        let spec = value.trim().strip_prefix("bytes=")?;
                        let (start, end) = spec.split_once('-')?;
                        let start = start.parse::<usize>().ok()?;
                        let end = if end.is_empty() {
                            payload.len().saturating_sub(1)
                        } else {
                            end.parse::<usize>()
                                .ok()?
                                .min(payload.len().saturating_sub(1))
                        };
                        Some((start, end))
                    });

                    if let Some((start, end)) =
                        range.filter(|_| known_length && !payload.is_empty())
                    {
                        let slice = &payload[start..=end];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            payload.len()
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(slice).await;
                        return;
                    }

                    let header = if known_length {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            payload.len()
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = socket.write_all(header.as_bytes()).await;
                    if let Some(limit) = stall_after_bytes {
                        let first = &payload[..limit.min(payload.len())];
                        let _ = socket.write_all(first).await;
                        let _ = socket.flush().await;
                        tokio::time::sleep(time::Duration::from_secs(30)).await;
                    } else {
                        let _ = socket.write_all(&payload).await;
                    }
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn stream_download_shared_storage_verifies_seek_unknown_zero_and_cancel() {
        // Case A: known length with nonzero seek (exercises Prefetching + gap-fill completion).
        let payload: Vec<u8> = (0..4096).map(|i| ((i * 7 + 3) % 256) as u8).collect();
        let (addr, server_a) = spawn_test_http_server(payload.clone(), true, None).await;
        let tempfile_a = Arc::new(NamedTempFile::new().unwrap());
        let stem_a = StemAudio::new_pending(Arc::clone(&tempfile_a), false);
        let stem_a_cb = stem_a.clone();
        let provider_a = PlaybackStorageProvider::Shared(SharedTempStorageProvider {
            tempfile: tempfile_a,
            stem_audio: stem_a.clone(),
        });
        let settings_a = Settings::default().prefetch_bytes(128).on_progress(
            move |stream: &stream_download::http::HttpStream<
                crate::http_client::WreqStreamClient,
            >,
                  state,
                  _cancel| {
                stem_a_cb.record_progress(stream.content_length(), &state);
            },
        );
        let mut reader_a = StreamDownload::new::<
            stream_download::http::HttpStream<crate::http_client::WreqStreamClient>,
        >(
            format!("http://{addr}/track.bin").parse().unwrap(),
            provider_a,
            settings_a,
        )
        .await
        .unwrap();
        let handle_a = reader_a.handle();
        let read_a = tokio::task::spawn_blocking(move || {
            reader_a.seek(SeekFrom::Start(2048)).unwrap();
            let mut tail = Vec::new();
            reader_a.read_to_end(&mut tail).unwrap();
            assert_eq!(tail, payload[2048..]);
            payload
        })
        .await
        .unwrap();
        tokio::time::timeout(time::Duration::from_secs(5), handle_a.wait_for_completion())
            .await
            .unwrap();
        assert_eq!(stem_a.content_len(), Some(4096));
        let mut full_a = Vec::new();
        stem_a.open().unwrap().read_to_end(&mut full_a).unwrap();
        assert_eq!(full_a, read_a);
        server_a.abort();

        // Case B: cancelled mid-download never marks StemAudio complete.
        let (addr_b, server_b) = spawn_test_http_server(vec![9u8; 4096], true, Some(256)).await;
        let tempfile_b = Arc::new(NamedTempFile::new().unwrap());
        let stem_b = StemAudio::new_pending(Arc::clone(&tempfile_b), false);
        let stem_b_cb = stem_b.clone();
        let provider_b = PlaybackStorageProvider::Shared(SharedTempStorageProvider {
            tempfile: tempfile_b,
            stem_audio: stem_b.clone(),
        });
        let settings_b = Settings::default().prefetch_bytes(64).on_progress(
            move |stream: &stream_download::http::HttpStream<
                crate::http_client::WreqStreamClient,
            >,
                  state,
                  _cancel| {
                stem_b_cb.record_progress(stream.content_length(), &state);
            },
        );
        let reader_b = StreamDownload::new::<
            stream_download::http::HttpStream<crate::http_client::WreqStreamClient>,
        >(
            format!("http://{addr_b}/stalled.bin").parse().unwrap(),
            provider_b,
            settings_b,
        )
        .await
        .unwrap();
        let handle_b = reader_b.handle();
        reader_b.cancel_download();
        tokio::time::timeout(time::Duration::from_secs(5), handle_b.wait_for_completion())
            .await
            .unwrap();
        assert!(stem_b.content_len().is_none());
        assert!(stem_b.open().is_none());
        server_b.abort();

        // Case C: unknown content length verifies positive contiguous range.
        let payload_c: Vec<u8> = (0..1500).map(|i| (i % 199) as u8).collect();
        let (addr_c, server_c) = spawn_test_http_server(payload_c.clone(), false, None).await;
        let tempfile_c = Arc::new(NamedTempFile::new().unwrap());
        let stem_c = StemAudio::new_pending(Arc::clone(&tempfile_c), false);
        let stem_c_cb = stem_c.clone();
        let provider_c = PlaybackStorageProvider::Shared(SharedTempStorageProvider {
            tempfile: tempfile_c,
            stem_audio: stem_c.clone(),
        });
        let settings_c = Settings::default().prefetch_bytes(64).on_progress(
            move |stream: &stream_download::http::HttpStream<
                crate::http_client::WreqStreamClient,
            >,
                  state,
                  _cancel| {
                stem_c_cb.record_progress(stream.content_length(), &state);
            },
        );
        let mut reader_c = StreamDownload::new::<
            stream_download::http::HttpStream<crate::http_client::WreqStreamClient>,
        >(
            format!("http://{addr_c}/unknown.bin").parse().unwrap(),
            provider_c,
            settings_c,
        )
        .await
        .unwrap();
        let handle_c = reader_c.handle();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            reader_c.read_to_end(&mut out).unwrap();
            assert_eq!(out, payload_c);
        })
        .await
        .unwrap();
        tokio::time::timeout(time::Duration::from_secs(5), handle_c.wait_for_completion())
            .await
            .unwrap();
        assert_eq!(stem_c.content_len(), Some(1500));
        let mut reopened_c = Vec::new();
        stem_c.open().unwrap().read_to_end(&mut reopened_c).unwrap();
        assert_eq!(reopened_c.len(), 1500);
        server_c.abort();

        // Case D: zero-length stream never verifies.
        let (addr_d, server_d) = spawn_test_http_server(Vec::new(), true, None).await;
        let tempfile_d = Arc::new(NamedTempFile::new().unwrap());
        let stem_d = StemAudio::new_pending(Arc::clone(&tempfile_d), false);
        let stem_d_cb = stem_d.clone();
        let provider_d = PlaybackStorageProvider::Shared(SharedTempStorageProvider {
            tempfile: tempfile_d,
            stem_audio: stem_d.clone(),
        });
        let settings_d = Settings::default().on_progress(
            move |stream: &stream_download::http::HttpStream<
                crate::http_client::WreqStreamClient,
            >,
                  state,
                  _cancel| {
                stem_d_cb.record_progress(stream.content_length(), &state);
            },
        );
        let reader_d = StreamDownload::new::<
            stream_download::http::HttpStream<crate::http_client::WreqStreamClient>,
        >(
            format!("http://{addr_d}/empty.bin").parse().unwrap(),
            provider_d,
            settings_d,
        )
        .await
        .unwrap();
        tokio::time::timeout(
            time::Duration::from_secs(5),
            reader_d.handle().wait_for_completion(),
        )
        .await
        .unwrap();
        assert!(stem_d.content_len().is_none());
        assert!(stem_d.open().is_none());
        server_d.abort();
    }

    #[test]
    fn player_retains_verified_stem_audio_on_same_track_and_url_for_hard_seek_and_bt_reprepare() {
        let verified = StemAudio::from_completed_fixture(&[7u8; 256]).unwrap();
        let seek_fresh = StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);
        seek_fresh.set_expected_len(256);
        let bt_fresh = StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);

        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);
        let signed_url = "https://cdn.example/audio?token=sig-1";

        // Initial commit publishes verified stem audio on source 1.
        player
            .commit_prepared_track(
                PreparedTrack {
                    request_id: 1,
                    track_id: Some(42),
                    track: Entry {
                        url: signed_url.into(),
                        ..Entry::default()
                    },
                    source: Box::new(Samples {
                        values: vec![1.0].into_iter(),
                        seek_succeeds: true,
                    }),
                    duration: Some(time::Duration::from_secs(30)),
                    logical_start_position: time::Duration::ZERO,
                    stem_audio: Some(verified.clone()),
                },
                false,
                false,
            )
            .unwrap();
        assert_eq!(player.current_source_id(), 1);
        assert_eq!(player.current_stem_audio(), Some(verified.clone()));

        // Accepted hard seek on exact same track_id + signed URL retains verified StemAudio
        // while advancing source_id and seeking the new playback source.
        player
            .commit_prepared_track_using(
                PreparedTrack {
                    request_id: 2,
                    track_id: Some(42),
                    track: Entry {
                        url: signed_url.into(),
                        ..Entry::default()
                    },
                    source: Box::new(Samples {
                        values: vec![0.5].into_iter(),
                        seek_succeeds: true,
                    }),
                    duration: Some(time::Duration::from_secs(30)),
                    logical_start_position: time::Duration::ZERO,
                    stem_audio: Some(seek_fresh),
                },
                |prepared| {
                    prepared
                        .apply_prepared_seek(time::Duration::from_secs(12))
                        .map_err(|error| anyhow::anyhow!("seek failed: {error:?}"))?;
                    Ok(true)
                },
            )
            .unwrap();
        assert_eq!(player.current_source_id(), 2);
        assert_eq!(player.position(), time::Duration::from_secs(12));
        assert_eq!(player.current_stem_audio(), Some(verified.clone()));

        // BT output-switch reprepare on exact same track_id + signed URL (with unknown expected_len)
        // also retains verified StemAudio while advancing source_id.
        let bt_prepared = PreparedTrack {
            request_id: 3,
            track_id: Some(42),
            track: Entry {
                url: signed_url.into(),
                ..Entry::default()
            },
            source: Box::new(Samples {
                values: vec![0.25].into_iter(),
                seek_succeeds: true,
            }),
            duration: Some(time::Duration::from_secs(30)),
            logical_start_position: time::Duration::from_secs(12),
            stem_audio: Some(bt_fresh),
        };
        let bt_url = Player::validate_prepared_track(&bt_prepared).unwrap();
        let (new_sink, _) = Sink::new();
        let (_old_sink, _old_lease) = player.replace_output(
            new_sink,
            2,
            crate::audio_manager::StreamLease::fake(),
            Some((bt_prepared, bt_url)),
            false,
            100,
        );
        assert_eq!(player.current_source_id(), 3);
        assert_eq!(player.current_stem_audio(), Some(verified));
    }

    #[test]
    fn player_replaces_stem_audio_on_mismatched_url_track_length_conflict_or_unverified_old() {
        let make_prepared =
            |request_id: u64, track_id: Option<u32>, url: &str, stem: Option<StemAudio>| {
                PreparedTrack {
                    request_id,
                    track_id,
                    track: Entry {
                        url: url.into(),
                        ..Entry::default()
                    },
                    source: Box::new(Samples {
                        values: vec![1.0].into_iter(),
                        seek_succeeds: true,
                    }),
                    duration: None,
                    logical_start_position: time::Duration::ZERO,
                    stem_audio: stem,
                }
            };

        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.set_finished_tx(tokio::sync::mpsc::channel(1).0);

        let verified_a = StemAudio::from_completed_fixture(&[1u8; 256]).unwrap();
        let fresh_diff_sig = StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);
        player
            .commit_prepared_track(
                make_prepared(
                    1,
                    Some(10),
                    "https://cdn.example/a?token=one",
                    Some(verified_a),
                ),
                false,
                false,
            )
            .unwrap();

        // Different signed query token must NOT reuse old verified artifact.
        player
            .commit_prepared_track(
                make_prepared(
                    2,
                    Some(10),
                    "https://cdn.example/a?token=two",
                    Some(fresh_diff_sig.clone()),
                ),
                false,
                false,
            )
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(fresh_diff_sig));

        // Previous unverified StemAudio must NOT be retained even on exact track_id + signed URL.
        let unverified_retry =
            StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);
        player
            .commit_prepared_track(
                make_prepared(
                    3,
                    Some(10),
                    "https://cdn.example/a?token=two",
                    Some(unverified_retry.clone()),
                ),
                false,
                false,
            )
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(unverified_retry));

        // Conflicting known byte length on fresh prepared artifact must NOT reuse old verified artifact.
        let verified_b = StemAudio::from_completed_fixture(&[2u8; 256]).unwrap();
        player
            .commit_prepared_track(
                make_prepared(
                    4,
                    Some(11),
                    "https://cdn.example/b?token=same",
                    Some(verified_b),
                ),
                false,
                false,
            )
            .unwrap();
        let conflicting_len = StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);
        conflicting_len.set_expected_len(512);
        player
            .commit_prepared_track(
                make_prepared(
                    5,
                    Some(11),
                    "https://cdn.example/b?token=same",
                    Some(conflicting_len.clone()),
                ),
                false,
                false,
            )
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(conflicting_len));

        // Different track_id or missing prior track_id must NOT reuse old verified artifact.
        let verified_c = StemAudio::from_completed_fixture(&[3u8; 256]).unwrap();
        player
            .commit_prepared_track(
                make_prepared(
                    6,
                    Some(12),
                    "https://cdn.example/c?token=same",
                    Some(verified_c),
                ),
                false,
                false,
            )
            .unwrap();
        let diff_track = StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);
        player
            .commit_prepared_track(
                make_prepared(
                    7,
                    Some(13),
                    "https://cdn.example/c?token=same",
                    Some(diff_track.clone()),
                ),
                false,
                false,
            )
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(diff_track));

        // Prior track_id None must never reuse even if verified.
        let verified_no_id = StemAudio::from_completed_fixture(&[4u8; 256]).unwrap();
        player
            .commit_prepared_track(
                make_prepared(
                    8,
                    None,
                    "https://cdn.example/d?token=same",
                    Some(verified_no_id),
                ),
                false,
                false,
            )
            .unwrap();
        let fresh_no_id = StemAudio::new_pending(Arc::new(NamedTempFile::new().unwrap()), true);
        player
            .commit_prepared_track(
                make_prepared(
                    9,
                    None,
                    "https://cdn.example/d?token=same",
                    Some(fresh_no_id.clone()),
                ),
                false,
                false,
            )
            .unwrap();
        assert_eq!(player.current_stem_audio(), Some(fresh_no_id));
    }
}
