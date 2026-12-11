use chrono::Local;
use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{
            AtomicBool, AtomicU32, AtomicU64, AtomicUsize,
            Ordering::{Relaxed, SeqCst},
        },
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use dashmap::DashMap;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tagged<T> {
    pub generation: u64,
    pub data: T,
}

impl<T> Tagged<T> {
    fn new(generation: u64, data: T) -> Self {
        Self { generation, data }
    }
}
use localsavefile::{localsavefile, LocalSaveFileCommon, LocalSaveFilePersistent};
use std::sync::LazyLock;
use tracing::{debug, error, info, trace, warn};

use crate::bandcamp::{
    api::{DiscoveryType, Format, Function, Genre, RecommendedType},
    models::{Album, AlbumID, TrackID},
};
use crate::bandmix::provider::{BandcampProvider, DiscoveryProvider};
use crate::settings::GenreFilterMode;

type AlbumListens = BTreeSet<TrackID>;

static GENERATION: AtomicU64 = AtomicU64::new(0);
static CLI_BLACKLIST: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static GENRE_FILTER_POLICY: LazyLock<Mutex<GenreFilterPolicy>> =
    LazyLock::new(|| Mutex::new(GenreFilterPolicy::default()));

#[derive(Clone)]
struct GenreFilterPolicy {
    genres: HashSet<String>,
    mode: GenreFilterMode,
}

impl Default for GenreFilterPolicy {
    fn default() -> Self {
        Self {
            genres: HashSet::new(),
            mode: GenreFilterMode::Blacklist,
        }
    }
}

// Discovery limits are working-set limits. They must not be used as terminal
// conditions: consuming an item makes room for the workers to continue.
static MAX_ALBUMS: AtomicUsize = AtomicUsize::new(8);
static MAX_TRACKS: AtomicUsize = AtomicUsize::new(16);
const ALBUM_URL_QUEUE_CAPACITY: usize = 8;
const ALBUM_QUEUE_CAPACITY: usize = 2;
struct PendingAlbumTracks {
    album_id: AlbumID,
    track_ids: Vec<TrackID>,
    next: usize,
}

pub struct DiscoveryRun {
    pub generation: u64,
    pub stop_workers: Arc<AtomicBool>,
    pub active_gate: Arc<AtomicBool>,
    stop_tx: watch::Sender<bool>,
    start_tx: watch::Sender<bool>,
    album_url_tx: Mutex<Option<mpsc::Sender<Tagged<String>>>>,
    album_url_rx: Mutex<Option<mpsc::Receiver<Tagged<String>>>>,
    album_url_queued: AtomicUsize,
    album_tx: Mutex<Option<mpsc::Sender<Tagged<AlbumID>>>>,
    album_rx: Mutex<Option<mpsc::Receiver<Tagged<AlbumID>>>>,
    album_queued: AtomicUsize,
    pub album_map: Arc<DashMap<AlbumID, Album>>,
    pub album_valid_tracks: Arc<DashMap<AlbumID, HashSet<TrackID>>>,
    pub track_locations: Arc<DashMap<TrackID, AlbumID>>,
    pub entry_cache: Arc<DashMap<TrackID, Entry>>,
    pending_tracks: Mutex<VecDeque<PendingAlbumTracks>>,
    active_albums: Mutex<HashSet<AlbumID>>,
    refill_tx: watch::Sender<u64>,
    pub url_exhausted: Arc<AtomicBool>,
    next_page: AtomicU32,
    pub provider: Arc<dyn DiscoveryProvider>,
    pub worker_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl DiscoveryRun {
    pub fn new(generation: u64, provider: Arc<dyn DiscoveryProvider>) -> Self {
        let (url_tx, url_rx) = mpsc::channel(ALBUM_URL_QUEUE_CAPACITY);
        let (alb_tx, alb_rx) = mpsc::channel(ALBUM_QUEUE_CAPACITY);
        let (stop_tx, _) = watch::channel(false);
        let (start_tx, _) = watch::channel(false);
        let (refill_tx, _) = watch::channel(0u64);
        Self {
            generation,
            stop_workers: Arc::new(AtomicBool::new(false)),
            active_gate: Arc::new(AtomicBool::new(false)),
            stop_tx,
            start_tx,
            album_url_tx: Mutex::new(Some(url_tx)),
            album_url_rx: Mutex::new(Some(url_rx)),
            album_url_queued: AtomicUsize::new(0),
            album_tx: Mutex::new(Some(alb_tx)),
            album_rx: Mutex::new(Some(alb_rx)),
            album_queued: AtomicUsize::new(0),
            album_map: Arc::new(DashMap::new()),
            album_valid_tracks: Arc::new(DashMap::new()),
            track_locations: Arc::new(DashMap::new()),
            entry_cache: Arc::new(DashMap::new()),
            pending_tracks: Mutex::new(VecDeque::new()),
            active_albums: Mutex::new(HashSet::new()),
            refill_tx,
            url_exhausted: Arc::new(AtomicBool::new(false)),
            next_page: AtomicU32::new(0),
            provider,
            worker_handles: Mutex::new(Vec::new()),
        }
    }

    fn stop_requested(&self) -> bool {
        GENERATION.load(Relaxed) != self.generation || self.stop_workers.load(SeqCst)
    }

    fn subscribe_stop(&self) -> watch::Receiver<bool> {
        self.stop_tx.subscribe()
    }

    fn open_gate(&self) {
        self.active_gate.store(true, SeqCst);
        let _ = self.start_tx.send(true);
    }

    fn request_stop(&self) {
        self.stop_workers.store(true, SeqCst);
        let _ = self.stop_tx.send(true);
    }
}

static ALBUM_LISTENS: LazyLock<DashMap<AlbumID, AlbumListens>> = LazyLock::new(DashMap::new);

// TODO: Expose cache and only add to it when a song has been 'listened' to
static DATA_CACHE_PERSISTENCE_ENABLED: AtomicBool = AtomicBool::new(true);
static DATA_CACHE: LazyLock<Mutex<TrackCache>> = LazyLock::new(|| {
    let (cache, persistence_enabled) = TrackCache::load_default();
    DATA_CACHE_PERSISTENCE_ENABLED.store(persistence_enabled, SeqCst);
    Mutex::new(cache)
});
static LAST_DISCOVERY_SAVE: LazyLock<Mutex<Option<std::time::Instant>>> =
    LazyLock::new(|| Mutex::new(None));
const DISCOVERY_SAVE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DiscoveryPhase {
    /// Discovery has not been started
    #[default]
    Uninitialized,
    /// Discovery threads are running; tracks are being loaded
    Loading,
    /// Discovery is complete; navigation is available
    Ready,
    /// Discovery encountered a fatal error
    Error(String),
    /// Provider returned no more pages. This is not a working-set condition.
    Exhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListKind {
    #[default]
    Unheard,
    Heard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NavigationCursor {
    list: ListKind,
    index: usize,
    valid: bool,
}

impl From<isize> for NavigationCursor {
    fn from(v: isize) -> Self {
        if v == isize::MIN {
            return Self::default();
        }
        if v >= 0 {
            Self {
                list: ListKind::Unheard,
                index: v as usize,
                valid: true,
            }
        } else {
            Self {
                list: ListKind::Heard,
                index: (-v - 1) as usize,
                valid: true,
            }
        }
    }
}

impl From<NavigationCursor> for isize {
    fn from(c: NavigationCursor) -> Self {
        if !c.valid {
            return isize::MIN;
        }
        match c.list {
            ListKind::Unheard => isize::try_from(c.index).unwrap_or(isize::MAX),
            ListKind::Heard => {
                let index = c.index.min((isize::MAX - 1) as usize) as isize;
                -index - 1
            }
        }
    }
}

impl NavigationCursor {
    pub fn new(list: ListKind, index: usize, len: usize) -> Option<Self> {
        if index < len {
            Some(Self {
                list,
                index,
                valid: true,
            })
        } else {
            None
        }
    }

    pub fn is_valid(&self) -> bool {
        self.valid
    }

    pub fn list(&self) -> ListKind {
        self.list
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn next(self, unheard_len: usize, heard_len: usize) -> Option<Self> {
        if !self.valid {
            return None;
        }
        match self.list {
            ListKind::Heard => {
                if self.index < heard_len.saturating_sub(1) {
                    Some(Self {
                        list: ListKind::Heard,
                        index: self.index + 1,
                        valid: true,
                    })
                } else if unheard_len > 0 {
                    Some(Self {
                        list: ListKind::Unheard,
                        index: 0,
                        valid: true,
                    })
                } else {
                    None
                }
            }
            ListKind::Unheard => {
                if self.index < unheard_len.saturating_sub(1) {
                    Some(Self {
                        list: ListKind::Unheard,
                        index: self.index + 1,
                        valid: true,
                    })
                } else {
                    None
                }
            }
        }
    }

    pub fn prev(self, _unheard_len: usize, heard_len: usize) -> Option<Self> {
        if !self.valid {
            return None;
        }
        match self.list {
            ListKind::Unheard => {
                if self.index > 0 {
                    Some(Self {
                        list: ListKind::Unheard,
                        index: self.index - 1,
                        valid: true,
                    })
                } else if heard_len > 0 {
                    Some(Self {
                        list: ListKind::Heard,
                        index: heard_len.saturating_sub(1),
                        valid: true,
                    })
                } else {
                    None
                }
            }
            ListKind::Heard => {
                if self.index > 0 {
                    Some(Self {
                        list: ListKind::Heard,
                        index: self.index - 1,
                        valid: true,
                    })
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct NavigationState {
    selected_id: Option<u32>,
    cursor: NavigationCursor,
    unheard_queue: Vec<u32>,
    heard_queue: Vec<u32>,
    phase: DiscoveryPhase,
    restore_did_reset: Option<bool>,
    // The nested option distinguishes a startup without a saved track from an
    // inactive restore decision. It is cleared when that decision is consumed.
    startup_saved_id: Option<Option<TrackID>>,
    // Number of heard entries ordered before the first startup unheard entry.
    // Later heard publications must not enlarge the startup seek-back range.
    startup_heard_prefix_len: Option<usize>,
    pending_seek_back: usize,
    pending_next: bool,
    pending_next_generation: Option<u64>,
    pending_next_expected: Option<TrackID>,
    current_generation: u64,
}

struct Discovery {
    navigation: Mutex<NavigationState>,
    current_run: Mutex<Option<Arc<DiscoveryRun>>>,
    lifecycle: Mutex<()>,
    transition: Mutex<()>,
}

static DISCOVERY: LazyLock<Discovery> = LazyLock::new(|| Discovery {
    navigation: Mutex::new(NavigationState::default()),
    current_run: Mutex::new(None),
    lifecycle: Mutex::new(()),
    transition: Mutex::new(()),
});

#[localsavefile(persist = true, version = 3, name = "discovery_cache")]
struct TrackCache {
    // Kept for backwards compatibility with version 1 cache files.
    #[savefile_versions = "..1"]
    last_cursor: savefile::Removed<usize>,
    track_ids: HashSet<u32>,
    #[savefile_versions = "1.."]
    album_ids: HashSet<u32>,
    #[savefile_versions = "2.."]
    selected_id: Option<u32>,
    #[savefile_versions = "2.."]
    cursor: isize,
    #[savefile_versions = "3.."]
    last_save_date: Option<String>,
}

const LEGACY_DISCOVERY_CACHE_FILENAME: &str = "bandmix.bandmix.discovery.trackcache.bin";

#[cfg(test)]
fn migrate_legacy_cache(legacy_path: &Path, canonical_path: &Path) -> bool {
    match crate::persistent_files::copy_legacy_if_missing(legacy_path, canonical_path) {
        Ok(()) => true,
        Err(error) => {
            warn!(
                legacy_path = %legacy_path.display(),
                canonical_path = %canonical_path.display(),
                error = %error,
                "Failed to migrate legacy discovery cache; persistence disabled"
            );
            false
        }
    }
}

impl TrackCache {
    fn state_directory() -> io::Result<PathBuf> {
        crate::temp::trial_root()
            .map(|root| Ok(root.join("data")))
            .unwrap_or_else(Self::get_dir_path)
    }

    fn canonical_path() -> io::Result<PathBuf> {
        Ok(Self::state_directory()?.join("discovery_cache.bin"))
    }

    fn load_from_paths(canonical_path: &Path, legacy_path: &Path) -> (Self, bool) {
        let loaded = crate::persistent_files::load_savefile_cache::<Self>(
            canonical_path,
            Some(legacy_path),
            Self::get_version(),
            "discovery cache",
        );
        (loaded.value, loaded.persistence_enabled)
    }

    fn load_default() -> (Self, bool) {
        let directory = match Self::state_directory() {
            Ok(directory) => directory,
            Err(error) => {
                warn!(error = %error, "Failed to locate discovery cache directory");
                return (Self::default(), false);
            }
        };
        let legacy_path = directory.join(LEGACY_DISCOVERY_CACHE_FILENAME);
        let canonical_path = directory.join("discovery_cache.bin");
        Self::load_from_paths(&canonical_path, &legacy_path)
    }
}

pub struct NavigationSnapshot {
    pub cursor: NavigationCursor,
    pub unheard: Vec<Entry>,
    pub heard: Vec<Entry>,
}

/// Return a bounded navigation window for rendering.
///
/// The navigation queues remain complete and are still used for playback and
/// cursor movement. Only the entries needed by the viewport are converted to
/// `Entry` values here, so a long-lived heard history cannot make every TUI
/// frame perform work proportional to the entire session history.
pub fn get_navigation_snapshot_with_limit(max_entries: usize) -> Option<NavigationSnapshot> {
    let (cursor, unheard_ids, heard_ids) = {
        let navigation = DISCOVERY.navigation.lock().ok()?;
        if navigation.unheard_queue.is_empty() && navigation.heard_queue.is_empty() {
            return None;
        }
        let (heard_start, heard_window) = navigation_window(
            &navigation.heard_queue,
            navigation.cursor,
            ListKind::Heard,
            max_entries,
        );
        let (unheard_start, unheard_window) = navigation_window(
            &navigation.unheard_queue,
            navigation.cursor,
            ListKind::Unheard,
            max_entries,
        );
        let local_cursor = NavigationCursor {
            list: navigation.cursor.list,
            index: navigation
                .cursor
                .index
                .saturating_sub(match navigation.cursor.list {
                    ListKind::Heard => heard_start,
                    ListKind::Unheard => unheard_start,
                }),
            valid: navigation.cursor.valid,
        };
        (local_cursor, unheard_window, heard_window)
    };
    let unheard = unheard_ids.into_iter().filter_map(get_entry).collect();
    let heard = heard_ids.into_iter().filter_map(get_entry).collect();
    Some(NavigationSnapshot {
        cursor,
        unheard,
        heard,
    })
}

fn navigation_window(
    queue: &[TrackID],
    cursor: NavigationCursor,
    list: ListKind,
    max_entries: usize,
) -> (usize, Vec<TrackID>) {
    if queue.is_empty() || max_entries == 0 {
        return (0, Vec::new());
    }

    let center = if cursor.list == list {
        cursor.index.min(queue.len() - 1)
    } else {
        0
    };
    let window_len = max_entries.min(queue.len());
    let mut start = center.saturating_sub(window_len / 2);
    if start + window_len > queue.len() {
        start = queue.len() - window_len;
    }
    (start, queue[start..start + window_len].to_vec())
}

const MAX_PENDING_SEEK_BACK: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekBackOutcome {
    Applied,
    Queued,
    Ignored,
}

fn clamp_seek_back(n: usize) -> usize {
    n.min(MAX_PENDING_SEEK_BACK)
}

fn apply_pending_seek_back(navigation: &mut NavigationState) -> bool {
    if navigation.pending_seek_back == 0 || navigation_track_id(navigation).is_none() {
        return false;
    }

    let pending = clamp_seek_back(navigation.pending_seek_back);
    navigation.pending_seek_back = 0;
    seek_back_from_cursor(navigation, pending, startup_heard_prefix_len(navigation))
}

fn seek_back_from_cursor(
    navigation: &mut NavigationState,
    steps: usize,
    heard_prefix_len: Option<usize>,
) -> bool {
    if navigation_track_id(navigation).is_none() {
        return false;
    }

    let heard_len = heard_prefix_len
        .unwrap_or(navigation.heard_queue.len())
        .min(navigation.heard_queue.len());
    for _ in 0..clamp_seek_back(steps) {
        let Some(previous) = navigation
            .cursor
            .prev(navigation.unheard_queue.len(), heard_len)
        else {
            break;
        };
        navigation.cursor = previous;
    }
    set_navigation_selection(navigation, navigation_track_id(navigation));
    true
}

fn startup_heard_prefix_len(navigation: &NavigationState) -> Option<usize> {
    navigation.startup_saved_id.is_some().then(|| {
        navigation
            .startup_heard_prefix_len
            .unwrap_or(0)
            .min(navigation.heard_queue.len())
    })
}

fn initialize_navigation_for_start(
    navigation: &mut NavigationState,
    saved_id: Option<TrackID>,
    generation: u64,
) {
    navigation.current_generation = generation;
    reset_pending_next(navigation);
    navigation.heard_queue.clear();
    navigation.unheard_queue.clear();
    navigation.selected_id = saved_id;
    // The persisted numeric cursor is only a hint. Startup selection follows
    // the first unheard track in provider order instead.
    navigation.cursor = NavigationCursor::default();
    navigation.phase = DiscoveryPhase::Loading;
    navigation.restore_did_reset = None;
    navigation.startup_saved_id = Some(saved_id);
    navigation.startup_heard_prefix_len = None;
    navigation.pending_seek_back = 0;
}

fn synchronize_navigation(navigation: &mut NavigationState, terminal: bool) -> bool {
    if matches!(
        &navigation.phase,
        DiscoveryPhase::Uninitialized | DiscoveryPhase::Error(_)
    ) {
        return false;
    }

    if navigation.phase == DiscoveryPhase::Ready {
        if navigation_track_id(navigation).is_some() {
            return true;
        }
        if let Some(cursor) =
            NavigationCursor::new(ListKind::Unheard, 0, navigation.unheard_queue.len())
        {
            navigation.cursor = cursor;
            set_navigation_selection(navigation, navigation_track_id(navigation));
            return true;
        }
        navigation.cursor = NavigationCursor::default();
        if terminal {
            reset_pending_next(navigation);
        }
        return false;
    }

    let Some(first_unheard) = navigation.unheard_queue.first().copied() else {
        // A saved track may now be heard, and an all-heard result has nothing
        // eligible to play. Keep its identity for the cache but never turn a
        // heard entry (or an invalid cursor) into a playback selection.
        navigation.cursor = NavigationCursor::default();
        if terminal {
            reset_pending_next(navigation);
        }
        return false;
    };

    if navigation.restore_did_reset.is_none() && navigation.startup_saved_id.is_some() {
        navigation.startup_heard_prefix_len = Some(navigation.heard_queue.len());
    }
    let saved_id = navigation
        .startup_saved_id
        .unwrap_or(navigation.selected_id);
    navigation.cursor = NavigationCursor::new(ListKind::Unheard, 0, navigation.unheard_queue.len())
        .expect("first unheard track exists");
    set_navigation_selection(navigation, Some(first_unheard));
    navigation.phase = DiscoveryPhase::Ready;

    // A Next request made while loading is not allowed to skip the first
    // eligible track once it appears.
    reset_pending_next(navigation);
    apply_pending_seek_back(navigation);
    navigation.restore_did_reset = Some(navigation.selected_id != saved_id);
    debug!(
        "Selected first unheard track {:?} at cursor {:?} (saved {:?})",
        navigation.selected_id, navigation.cursor, saved_id
    );
    true
}

fn finish_navigation(navigation: &mut NavigationState, naturally_exhausted: bool) {
    if matches!(
        &navigation.phase,
        DiscoveryPhase::Uninitialized | DiscoveryPhase::Error(_)
    ) {
        return;
    }

    synchronize_navigation(navigation, naturally_exhausted);
    if naturally_exhausted {
        if navigation_track_id(navigation).is_none() {
            navigation.cursor = NavigationCursor::default();
        }
        navigation.phase = DiscoveryPhase::Exhausted;
    }
}

fn navigation_track_id(navigation: &NavigationState) -> Option<TrackID> {
    navigation_track_id_at(navigation, navigation.cursor)
}

fn navigation_track_id_at(
    navigation: &NavigationState,
    cursor: NavigationCursor,
) -> Option<TrackID> {
    if !cursor.is_valid() {
        return None;
    }
    match cursor.list() {
        ListKind::Unheard => navigation.unheard_queue.get(cursor.index()).copied(),
        ListKind::Heard => navigation.heard_queue.get(cursor.index()).copied(),
    }
}

fn run_is_current(run: &DiscoveryRun, generation: u64) -> bool {
    run.generation == generation
        && GENERATION.load(Relaxed) == generation
        && !run.stop_workers.load(Relaxed)
}

fn safe_unheard_start(navigation: &NavigationState) -> usize {
    if navigation.phase == DiscoveryPhase::Loading || navigation.cursor.list() == ListKind::Heard {
        return 0;
    }
    navigation
        .cursor
        .index()
        .min(navigation.unheard_queue.len())
}

/// Copy the queue slice needed for capacity accounting while navigation is
/// locked. Callers must classify these IDs only after this function returns,
/// because `track_heard` acquires `DATA_CACHE`.
fn snapshot_unheard_for_capacity(navigation: &NavigationState) -> Vec<TrackID> {
    let start = safe_unheard_start(navigation);
    navigation
        .unheard_queue
        .get(start..)
        .unwrap_or_default()
        .to_vec()
}

fn reset_pending_next(navigation: &mut NavigationState) {
    navigation.pending_next = false;
    navigation.pending_next_generation = None;
    navigation.pending_next_expected = None;
}

fn apply_pending_next(navigation: &mut NavigationState, generation: u64) -> Option<TrackID> {
    if !navigation.pending_next {
        return None;
    }

    if navigation.phase == DiscoveryPhase::Loading && navigation_track_id(navigation).is_none() {
        return None;
    }

    if navigation.pending_next_generation != Some(generation)
        || navigation.pending_next_expected != navigation.selected_id
    {
        reset_pending_next(navigation);
        return None;
    }

    let selected_id = next_navigation(navigation);
    reset_pending_next(navigation);
    selected_id
}

fn next_navigation(navigation: &mut NavigationState) -> Option<TrackID> {
    let cursor = navigation
        .cursor
        .next(navigation.unheard_queue.len(), navigation.heard_queue.len())?;
    let track_id = navigation_track_id_at(navigation, cursor)?;
    navigation.cursor = cursor;
    set_navigation_selection(navigation, Some(track_id));
    reset_pending_next(navigation);
    Some(track_id)
}

fn request_next_navigation(navigation: &mut NavigationState) -> Option<TrackID> {
    let selected_id = next_navigation(navigation);
    if selected_id.is_none() {
        queue_pending_next(navigation);
    }
    selected_id
}

fn set_navigation_selection(navigation: &mut NavigationState, selected_id: Option<TrackID>) {
    navigation.selected_id = selected_id;
    update_startup_restore_reset(navigation);
}

fn update_startup_restore_reset(navigation: &mut NavigationState) {
    if let (Some(saved_id), Some(_)) = (navigation.startup_saved_id, navigation.restore_did_reset) {
        navigation.restore_did_reset = Some(navigation.selected_id != saved_id);
    }
}

fn queue_pending_next(navigation: &mut NavigationState) {
    navigation.pending_next = true;
    navigation.pending_next_generation = Some(navigation.current_generation);
    navigation.pending_next_expected = navigation_track_id(navigation);
}

fn listened_album_is_complete(valid_tracks: &HashSet<TrackID>, listens: &AlbumListens) -> bool {
    listens.len() >= valid_tracks.len() && valid_tracks.iter().all(|id| listens.contains(id))
}

fn unmark_listened_tracks(
    tracks: &[(TrackID, AlbumID)],
    album_listens: &DashMap<AlbumID, AlbumListens>,
    album_valid_tracks: &DashMap<AlbumID, HashSet<TrackID>>,
    cache: &mut TrackCache,
) {
    let mut album_ids = HashSet::new();
    for (track_id, album_id) in tracks {
        if let Some(mut listens) = album_listens.get_mut(album_id) {
            listens.remove(track_id);
        }
        cache.track_ids.remove(track_id);
        album_ids.insert(*album_id);
    }

    for album_id in album_ids {
        let still_listened = album_valid_tracks
            .get(&album_id)
            .and_then(|valid| {
                album_listens
                    .get(&album_id)
                    .map(|listens| listened_album_is_complete(&valid, &listens))
            })
            .unwrap_or(false);
        if !still_listened {
            cache.album_ids.remove(&album_id);
        }
    }
}

fn track_heard(track_id: TrackID) -> bool {
    if let Ok(tc) = DATA_CACHE.lock() {
        track_is_heard(track_id, &tc)
    } else {
        debug!("Failed to lock data cache (poisoned)");
        false
    }
}

fn track_is_heard(track_id: TrackID, cache: &TrackCache) -> bool {
    cache.track_ids.contains(&track_id)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AlbumMetadataTags {
    genre: Option<Arc<str>>,
    secondary_tag: Option<Arc<str>>,
}

fn parse_known_genre(tag: &str) -> Option<Genre> {
    use std::str::FromStr;

    let normalized = tag.to_lowercase();
    match Genre::from_str(&normalized) {
        Ok(Genre::all) | Err(_) => None,
        Ok(genre) => Some(genre),
    }
}

fn album_metadata_tags(tags: Option<&str>) -> AlbumMetadataTags {
    let Some(tags) = tags else {
        return AlbumMetadataTags::default();
    };

    let mut useful_tags = Vec::new();
    for raw in tags.split(',') {
        let tag = raw.trim();
        if tag.is_empty() || tag.chars().any(char::is_control) || tag.eq_ignore_ascii_case("all") {
            continue;
        }
        useful_tags.push((tag, parse_known_genre(tag)));
    }

    let primary_idx = useful_tags.iter().position(|(_, parsed)| parsed.is_some());
    let primary_genre = primary_idx.and_then(|idx| useful_tags[idx].1.as_ref());

    let genre = primary_genre
        .copied()
        .and_then(Genre::label)
        .map(Arc::<str>::from);

    let secondary_tag =
        useful_tags
            .iter()
            .find_map(|(tag, parsed)| match (primary_genre, parsed.as_ref()) {
                (Some(primary), Some(candidate)) if primary == candidate => None,
                _ => Some(Arc::<str>::from(*tag)),
            });

    AlbumMetadataTags {
        genre,
        secondary_tag,
    }
}

fn matches_genre_filter(tags: Option<&str>, genres: &HashSet<String>) -> bool {
    let Some(tags) = tags else {
        return false;
    };
    let tags_lower = tags.to_lowercase();
    genres
        .iter()
        .any(|genre| tags_lower.contains(&genre.to_lowercase()))
}

fn matches_saved_genre_filter(tags: Option<&str>, genres: &HashSet<String>) -> bool {
    let Some(tags) = tags else {
        return false;
    };
    let tags_lower = tags.to_lowercase();
    genres.iter().any(|genre| {
        let genre_lower = genre.to_lowercase();
        tags_lower.contains(&genre_lower)
            || saved_genre_alias(&genre_lower).is_some_and(|alias| tags_lower.contains(alias))
    })
}

fn saved_genre_alias(genre: &str) -> Option<&'static str> {
    use std::str::FromStr;

    let parsed = Genre::from_str(genre).ok()?;
    if parsed.slug() == genre {
        parsed.alias()
    } else {
        Some(parsed.slug())
    }
}

fn album_is_excluded(
    tags: Option<&str>,
    cli_blacklist: &HashSet<String>,
    genre_policy: &GenreFilterPolicy,
) -> bool {
    if matches_genre_filter(tags, cli_blacklist) {
        return true;
    }
    if genre_policy.genres.is_empty() {
        return false;
    }

    let matches_saved_filter = matches_saved_genre_filter(tags, &genre_policy.genres);
    match genre_policy.mode {
        GenreFilterMode::Blacklist => matches_saved_filter,
        GenreFilterMode::Whitelist => !matches_saved_filter,
    }
}

fn album_is_excluded_by_current_policy(album: &Album) -> bool {
    let cli_blacklist = match CLI_BLACKLIST.lock() {
        Ok(blacklist) => blacklist.clone(),
        Err(_) => {
            error!("CLI_BLACKLIST lock poisoned");
            HashSet::new()
        }
    };
    let genre_policy = match GENRE_FILTER_POLICY.lock() {
        Ok(policy) => policy.clone(),
        Err(_) => {
            error!("GENRE_FILTER_POLICY lock poisoned");
            GenreFilterPolicy::default()
        }
    };
    album_is_excluded(album.tags.as_deref(), &cli_blacklist, &genre_policy)
}

enum AlbumUrlTaskResult {
    Success(usize),
    Stopped,       // Graceful stop: GENERATION changed
    Error(String), // Real error that should be retried
}

async fn until_stopped<F: std::future::Future>(
    stop_rx: &mut watch::Receiver<bool>,
    run: &DiscoveryRun,
    fut: F,
) -> Option<F::Output> {
    if run.stop_requested() || *stop_rx.borrow() {
        return None;
    }
    tokio::pin!(fut);
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stopped| stopped) => None,
        res = &mut fut => Some(res),
    }
}

async fn wait_for_active_gate(run: &DiscoveryRun, stop_rx: &mut watch::Receiver<bool>) -> bool {
    let mut start_rx = run.start_tx.subscribe();
    loop {
        if run.stop_requested() || *stop_rx.borrow() {
            return false;
        }
        if run.active_gate.load(SeqCst) || *start_rx.borrow_and_update() {
            return true;
        }
        tokio::select! {
            biased;
            _ = stop_rx.wait_for(|&stopped| stopped) => return false,
            res = start_rx.changed() => {
                if res.is_err() {
                    return false;
                }
            }
        }
    }
}

fn tracks_buffer_full() -> bool {
    let max_tracks = MAX_TRACKS.load(Relaxed);
    if max_tracks == 0 {
        return false;
    }
    let unread_ids = DISCOVERY
        .navigation
        .lock()
        .map(|navigation| snapshot_unheard_for_capacity(&navigation))
        .unwrap_or_default();
    unread_ids
        .iter()
        .filter(|track_id| !track_heard(**track_id))
        .count()
        >= max_tracks
}

fn albums_buffer_full(run: &DiscoveryRun) -> bool {
    let max_albums = MAX_ALBUMS.load(Relaxed);
    let active_albums_full = run
        .active_albums
        .lock()
        .map(|active| max_albums > 0 && active.len() >= max_albums)
        .unwrap_or(true);
    active_albums_full || tracks_buffer_full()
}

async fn wait_until_capacity(
    run: &DiscoveryRun,
    stop_rx: &mut watch::Receiver<bool>,
    refill_rx: &mut watch::Receiver<u64>,
    is_full: impl Fn() -> bool,
) -> bool {
    loop {
        let _ = *refill_rx.borrow_and_update();
        if run.stop_requested() || *stop_rx.borrow() {
            return false;
        }
        if !is_full() {
            return true;
        }
        tokio::select! {
            biased;
            _ = stop_rx.wait_for(|&stopped| stopped) => return false,
            res = refill_rx.changed() => {
                if res.is_err() {
                    return false;
                }
            }
        }
    }
}

async fn discovery_load_album_urls_task(
    run: &Arc<DiscoveryRun>,
    stop_rx: &mut watch::Receiver<bool>,
    album_url_tx: &mpsc::Sender<Tagged<String>>,
    function: &Function,
) -> AlbumUrlTaskResult {
    if !wait_for_active_gate(run, stop_rx).await {
        return AlbumUrlTaskResult::Stopped;
    }

    info!(
        "Discovery load album URLs task starting (gen {})",
        run.generation
    );

    let Some(res) = until_stopped(stop_rx, run, run.provider.fetch_album_urls(function)).await
    else {
        return AlbumUrlTaskResult::Stopped;
    };
    let urls = match res {
        Ok(urls) => urls,
        Err(e) => return AlbumUrlTaskResult::Error(e.to_string()),
    };

    let mut count = 0;
    for url in urls {
        let item = Tagged::new(run.generation, url);
        match until_stopped(stop_rx, run, album_url_tx.send(item)).await {
            Some(Ok(())) => {
                run.album_url_queued.fetch_add(1, Relaxed);
                count += 1;
            }
            Some(Err(_)) => {
                warn!("Error pushing to Album URL queue (receiver closed)");
                break;
            }
            None => return AlbumUrlTaskResult::Stopped,
        }
    }
    info!(
        "Pushed {} album URLs to queue (gen {})",
        count, run.generation
    );
    AlbumUrlTaskResult::Success(count)
}

async fn sleep_interruptible(
    stop_rx: &mut watch::Receiver<bool>,
    run: &DiscoveryRun,
    duration: Duration,
) -> bool {
    until_stopped(stop_rx, run, tokio::time::sleep(duration))
        .await
        .is_some()
}

async fn discovery_load_albums_job(run: Arc<DiscoveryRun>) {
    let gen = run.generation;
    let mut stop_rx = run.subscribe_stop();
    if !wait_for_active_gate(&run, &mut stop_rx).await {
        return;
    }
    let Some(mut album_url_rx) = run.album_url_rx.lock().unwrap().take() else {
        return;
    };
    let Some(album_tx) = run.album_tx.lock().unwrap().take() else {
        return;
    };
    let mut refill_rx = run.refill_tx.subscribe();

    info!("Starting Discovery load Albums job (gen {})", gen);
    let mut consecutive_gates = 0u32;
    loop {
        if !wait_until_capacity(&run, &mut stop_rx, &mut refill_rx, || {
            albums_buffer_full(&run)
        })
        .await
        {
            break;
        }

        let Some(maybe_url) = until_stopped(&mut stop_rx, &run, album_url_rx.recv()).await else {
            break;
        };
        let Some(tagged_url) = maybe_url else {
            break;
        };
        run.album_url_queued
            .fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)))
            .ok();

        if tagged_url.generation != gen {
            continue;
        }

        let url = tagged_url.data;
        let mut url_gate_attempts = 0u32;
        let album_result = loop {
            let Some(res) = until_stopped(&mut stop_rx, &run, run.provider.fetch_album(&url)).await
            else {
                return;
            };
            match res {
                Ok(album) => break Ok(album),
                Err(err) => {
                    let err_msg = err.to_string();
                    if crate::http_client::is_gate_error_message(&err_msg) && url_gate_attempts < 2
                    {
                        url_gate_attempts += 1;
                        consecutive_gates = consecutive_gates.saturating_add(1);
                        let shift = (consecutive_gates - 1).min(2);
                        let backoff = Duration::from_secs(15 * (1u64 << shift));
                        warn!(
                            "Rate-limit/gate response fetching album ({}); retrying same URL after {}s: {}",
                            err_msg,
                            backoff.as_secs(),
                            url
                        );
                        if !sleep_interruptible(&mut stop_rx, &run, backoff).await {
                            return;
                        }
                        continue;
                    }
                    break Err(err);
                }
            }
        };

        if !run_is_current(&run, gen) {
            break;
        }
        match album_result {
            Ok(album) => {
                consecutive_gates = 0;
                trace!("Processing Album : {}", album.name);
                if album_is_excluded_by_current_policy(&album) {
                    info!("Filtered Album: {}", album.name);
                } else {
                    let id = album.id;
                    if !run_is_current(&run, gen) {
                        break;
                    }
                    if !admit_album(&run, gen, id, album) {
                        continue;
                    }
                    let item = Tagged::new(gen, id);
                    match until_stopped(&mut stop_rx, &run, album_tx.send(item)).await {
                        Some(Ok(())) => {
                            run.album_queued.fetch_add(1, Relaxed);
                        }
                        Some(Err(_)) => {
                            warn!("Album error pushing to queue : {}", id);
                            break;
                        }
                        None => break,
                    }
                }
            }
            Err(err) => {
                let err_msg = err.to_string();
                warn!("Failed to fetch Album ({}): {}", err_msg, url);
                if crate::http_client::is_gate_error_message(&err_msg) {
                    consecutive_gates = consecutive_gates.saturating_add(1);
                    let shift = (consecutive_gates - 1).min(2);
                    let backoff = Duration::from_secs(15 * (1u64 << shift));
                    if !sleep_interruptible(&mut stop_rx, &run, backoff).await {
                        break;
                    }
                }
            }
        }
    }
    trace!("Stopping albums job");
}

fn admit_album(
    run: &DiscoveryRun,
    gen: u64,
    id: AlbumID,
    album: crate::bandcamp::models::Album,
) -> bool {
    let inserted = match run.album_map.entry(id) {
        dashmap::mapref::entry::Entry::Vacant(slot) => {
            slot.insert(album);
            true
        }
        dashmap::mapref::entry::Entry::Occupied(_) => {
            warn!("Album collision pushing to map : {}", &id);
            false
        }
    };
    if !inserted {
        return false;
    }
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
    if !run_is_current(run, gen) {
        return false;
    }
    ALBUM_LISTENS.entry(id).or_default();
    true
}

fn insert_track_location_if_vacant(
    track_locations: &DashMap<TrackID, AlbumID>,
    track_id: TrackID,
    album_id: AlbumID,
) -> bool {
    match track_locations.entry(track_id) {
        dashmap::mapref::entry::Entry::Vacant(slot) => {
            slot.insert(album_id);
            true
        }
        dashmap::mapref::entry::Entry::Occupied(_) => false,
    }
}

async fn discovery_load_tracks_job(run: Arc<DiscoveryRun>) {
    let gen = run.generation;
    let mut stop_rx = run.subscribe_stop();
    if !wait_for_active_gate(&run, &mut stop_rx).await {
        return;
    }
    let Some(mut album_rx) = run.album_rx.lock().unwrap().take() else {
        return;
    };
    let mut refill_rx = run.refill_tx.subscribe();

    while !run.stop_requested() {
        while publish_pending_tracks(&run, gen) {}

        if !wait_until_capacity(&run, &mut stop_rx, &mut refill_rx, tracks_buffer_full).await {
            break;
        }

        // After waking for track capacity, drain pending_tracks before pulling
        // another album so active_albums cannot deadlock at MAX_ALBUMS.
        if publish_pending_tracks(&run, gen) {
            continue;
        }
        let has_pending = run
            .pending_tracks
            .lock()
            .map(|pending| !pending.is_empty())
            .unwrap_or(false);
        if has_pending {
            continue;
        }

        let Some(maybe_album) = until_stopped(&mut stop_rx, &run, album_rx.recv()).await else {
            break;
        };
        let Some(tagged_album) = maybe_album else {
            while publish_pending_tracks(&run, gen) {}
            let pending_empty = run
                .pending_tracks
                .lock()
                .map(|pending| pending.is_empty())
                .unwrap_or(false);
            let should_exhaust = run.url_exhausted.load(Relaxed) && pending_empty;
            let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
            if let Ok(mut navigation) = DISCOVERY.navigation.lock() {
                if run_is_current(&run, gen)
                    && !matches!(navigation.phase, DiscoveryPhase::Error(_))
                {
                    finish_navigation(&mut navigation, should_exhaust);
                }
            }
            if run_is_current(&run, gen) {
                save_navigation(true);
            }
            break;
        };
        run.album_queued
            .fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)))
            .ok();

        if tagged_album.generation != gen {
            continue;
        }

        let album_id = tagged_album.data;
        let Some(album) = run.album_map.get(&album_id).map(|album| album.clone()) else {
            warn!("Failed to get album map for tracks");
            continue;
        };
        if !run_is_current(&run, gen) {
            break;
        }
        if let Ok(mut active) = run.active_albums.lock() {
            active.insert(album_id);
        }

        trace!("Processing Tracks : {}", album.name);

        let mut tracks: Vec<&crate::bandcamp::models::Track> = album.tracks.values().collect();
        tracks.sort_by_key(|t| t.num);

        // Snapshot valid items first to avoid holding DashMap guard while locking navigation
        let mut valid_ids: HashSet<TrackID> = HashSet::new();
        let mut ordered_valid_ids: Vec<TrackID> = Vec::new();

        for track in tracks {
            if track.valid() {
                if !run_is_current(&run, gen) {
                    break;
                } else if !insert_track_location_if_vacant(&run.track_locations, track.id, album.id)
                {
                    warn!("Track collision pushing to map: {}", track.id);
                } else {
                    valid_ids.insert(track.id);
                    ordered_valid_ids.push(track.id);
                }
            }
            if GENERATION.load(Relaxed) != gen || run.stop_workers.load(Relaxed) {
                break;
            }
        }

        if !run_is_current(&run, gen) {
            break;
        }

        // Store the cached valid track IDs for this album
        if !run_is_current(&run, gen) {
            break;
        }
        if run
            .album_valid_tracks
            .insert(album_id, valid_ids.clone())
            .is_some()
        {
            warn!("Album valid tracks collision: {}", album_id);
        }

        if !ordered_valid_ids.is_empty() {
            let metadata = album_metadata_tags(album.tags.as_deref());
            for track_id in &ordered_valid_ids {
                if let Some(track) = album.tracks.get(track_id) {
                    if !run_is_current(&run, gen) {
                        break;
                    }
                    run.entry_cache.insert(
                        *track_id,
                        Entry {
                            name: Arc::clone(&track.name),
                            artist: Arc::clone(&album.artist),
                            album_name: Arc::clone(&album.name),
                            album_art_url: album.album_art_url.clone(),
                            url: Arc::clone(&track.url),
                            genre: metadata.genre.clone(),
                            secondary_tag: metadata.secondary_tag.clone(),
                        },
                    );
                }
            }
        }
        if !run_is_current(&run, gen) {
            break;
        }
        if let Ok(mut pending) = run.pending_tracks.lock() {
            if !run_is_current(&run, gen) {
                break;
            }
            if ordered_valid_ids.is_empty() {
                if let Ok(mut active) = run.active_albums.lock() {
                    active.remove(&album_id);
                }
            } else {
                pending.push_back(PendingAlbumTracks {
                    album_id,
                    track_ids: ordered_valid_ids,
                    next: 0,
                });
            }
        }
    }
    trace!("Stopping tracks job");
}

/// Publish only as much as the rolling working set can hold. Heard tracks are
/// retained for the existing Hrd view, while unread tracks consume capacity.
fn publish_pending_tracks(run: &Arc<DiscoveryRun>, gen: u64) -> bool {
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
    let mut pending = match run.pending_tracks.lock() {
        Ok(pending) => pending,
        Err(_) => return false,
    };
    if !run_is_current(run, gen) {
        return false;
    }
    let Some(front) = pending.front_mut() else {
        return false;
    };

    let max_tracks = MAX_TRACKS.load(Relaxed);
    let unread_ids = DISCOVERY
        .navigation
        .lock()
        .map(|navigation| snapshot_unheard_for_capacity(&navigation))
        .unwrap_or_default();
    // Classify after releasing navigation. track_heard takes DATA_CACHE, so it
    // must never be called while the navigation mutex is held.
    let unread_count = unread_ids
        .iter()
        .filter(|track_id| !track_heard(**track_id))
        .count();
    let Some(publication) =
        collect_pending_album_tracks(front, unread_count, max_tracks, track_heard)
    else {
        return false;
    };
    let album_id = front.album_id;
    let mut synchronized = false;
    let mut finished = false;
    if let Ok(mut navigation) = DISCOVERY.navigation.lock() {
        if navigation.current_generation != gen || !run_is_current(run, gen) {
            return false;
        }
        let Some(front) = pending.front_mut() else {
            return false;
        };
        (finished, synchronized) =
            publish_pending_album_tracks(&mut navigation, front, publication, gen);
    }
    if finished {
        pending.pop_front();
        if let Ok(mut active) = run.active_albums.lock() {
            active.remove(&album_id);
        }
        run.refill_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }
    if synchronized {
        save_navigation(true);
    }
    true
}

fn available_unheard_capacity(unheard_count: usize, max_tracks: usize) -> usize {
    if max_tracks == 0 {
        usize::MAX
    } else {
        max_tracks.saturating_sub(unheard_count)
    }
}

fn publish_capacity_reached(
    heard: bool,
    published_unheard: usize,
    unread_count: usize,
    max_tracks: usize,
) -> bool {
    !heard && published_unheard >= available_unheard_capacity(unread_count, max_tracks)
}

fn collect_publishable_tracks(
    track_ids: &[TrackID],
    start: usize,
    unread_count: usize,
    max_tracks: usize,
    mut track_is_heard: impl FnMut(TrackID) -> bool,
) -> (usize, Vec<(TrackID, bool)>) {
    let mut next = start;
    let mut published_unheard = 0;
    let mut published = Vec::new();
    while next < track_ids.len() {
        let track_id = track_ids[next];
        let heard = track_is_heard(track_id);
        if publish_capacity_reached(heard, published_unheard, unread_count, max_tracks) {
            break;
        }
        next += 1;
        if !heard {
            published_unheard += 1;
        }
        published.push((track_id, heard));
    }
    (next, published)
}

fn collect_pending_album_tracks(
    pending: &PendingAlbumTracks,
    unread_count: usize,
    max_tracks: usize,
    track_is_heard: impl FnMut(TrackID) -> bool,
) -> Option<PendingTrackPublication> {
    let (next, published) = collect_publishable_tracks(
        &pending.track_ids,
        pending.next,
        unread_count,
        max_tracks,
        track_is_heard,
    );
    if published.is_empty() {
        return None;
    }
    Some(PendingTrackPublication {
        next,
        published,
        finished: next == pending.track_ids.len(),
    })
}

struct PendingTrackPublication {
    next: usize,
    published: Vec<(TrackID, bool)>,
    finished: bool,
}

fn publish_pending_album_tracks(
    navigation: &mut NavigationState,
    pending: &mut PendingAlbumTracks,
    publication: PendingTrackPublication,
    generation: u64,
) -> (bool, bool) {
    let finished = publication.finished;
    pending.next = publication.next;
    let synchronized = publish_classified_tracks(navigation, publication.published, generation);
    (finished, synchronized)
}

fn publish_classified_tracks(
    navigation: &mut NavigationState,
    published: impl IntoIterator<Item = (TrackID, bool)>,
    generation: u64,
) -> bool {
    let mut first_unheard_in_batch = None;
    for (track_id, heard) in published {
        if heard {
            navigation.heard_queue.push(track_id);
        } else {
            if first_unheard_in_batch.is_none() {
                first_unheard_in_batch = Some(navigation.heard_queue.len());
            }
            navigation.unheard_queue.push(track_id);
        }
    }
    if navigation.startup_saved_id.is_some() && navigation.startup_heard_prefix_len.is_none() {
        if let Some(prefix_len) = first_unheard_in_batch {
            navigation.startup_heard_prefix_len = Some(prefix_len);
        }
    }
    let synchronized = synchronize_navigation(navigation, false);
    let _ = apply_pending_next(navigation, generation);
    synchronized
}

async fn discovery_page_urls_job(run: Arc<DiscoveryRun>, function: Function) {
    discovery_page_urls_job_with_delay(run, function, Duration::from_secs(5)).await;
}

async fn discovery_page_urls_job_with_delay(
    run: Arc<DiscoveryRun>,
    mut function: Function,
    base_retry_delay: Duration,
) {
    let gen = run.generation;
    let mut stop_rx = run.subscribe_stop();
    let Some(album_url_tx) = run.album_url_tx.lock().unwrap().take() else {
        return;
    };
    info!("Starting Discovery load URLs job (gen {})", gen);
    let mut page = run.next_page.load(Relaxed);
    let mut consecutive_failures = 0u32;
    const MAX_CONSECUTIVE_FAILURES: u32 = 5;

    while !run.stop_requested() {
        match discovery_load_album_urls_task(&run, &mut stop_rx, &album_url_tx, &function).await {
            AlbumUrlTaskResult::Success(count) => {
                consecutive_failures = 0;
                if count == 0 {
                    info!(
                        "Discovery API returned 0 items on page {}; stopping fetch",
                        page
                    );
                    run.url_exhausted.store(true, Relaxed);
                    break;
                }
                page += 1;
                run.next_page.store(page, Relaxed);
                function.update_get_web_page(page);
            }
            AlbumUrlTaskResult::Stopped => {
                info!("Discovery URL task stopped gracefully (page {})", page);
                break;
            }
            AlbumUrlTaskResult::Error(reason) => {
                consecutive_failures += 1;
                let gated = crate::http_client::is_gate_error_message(&reason);
                if !gated && consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                    error!(
                        "Discovery URL fetch failed {} consecutive times for page {}, giving up: {}",
                        consecutive_failures, page, reason
                    );
                    set_phase_if_current(
                        &run,
                        gen,
                        DiscoveryPhase::Error(format!(
                            "URL fetch failed {} times for page {}: {}",
                            consecutive_failures, page, reason
                        )),
                    );
                    break;
                }
                let backoff = if gated {
                    Duration::from_secs(15 * (1u64 << (consecutive_failures - 1).min(2)))
                } else {
                    base_retry_delay
                };
                warn!(
                    "Album URL task failed for page {} (attempt {}, gated={}), backing off {}s: {}",
                    page,
                    consecutive_failures,
                    gated,
                    backoff.as_secs(),
                    reason
                );
                if !sleep_interruptible(&mut stop_rx, &run, backoff).await {
                    break;
                }
                // Do NOT advance page; retry the same page on next iteration
            }
        }
    }
    trace!("Stopping urls job");
}

pub fn start(
    genre: Option<Genre>,
    discovery_type: Option<DiscoveryType>,
    format: Option<Format>,
    recommended_type: Option<RecommendedType>,
) -> Result<(), String> {
    info!("Starting discovery pipeline...");

    let _transition_lock = DISCOVERY
        .transition
        .lock()
        .expect("transition lock poisoned");

    // 1. Stop and join any existing run before starting a new one
    let old_run = {
        let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
        let run = DISCOVERY
            .current_run
            .lock()
            .expect("current_run lock poisoned")
            .take();
        if let Some(ref r) = run {
            r.request_stop();
        }
        run
    };

    if let Some(run) = old_run {
        info!("Joining existing discovery run...");
        join_run(run);
    }

    // 2. Re-acquire lifecycle lock for the rest of the startup process
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");

    let gen = GENERATION.fetch_add(1, SeqCst) + 1;
    let provider: Arc<dyn DiscoveryProvider> = Arc::new(BandcampProvider);
    let run = Arc::new(DiscoveryRun::new(gen, provider));

    // 3. Synchronize navigation state
    {
        // Snapshot persistence before taking navigation. save_cursor uses the
        // opposite order (navigation snapshot, then cache), so never hold the
        // cache guard while acquiring navigation.
        let cached_selected_id = DATA_CACHE
            .lock()
            .expect("DATA_CACHE lock poisoned")
            .selected_id;
        let mut navigation = DISCOVERY
            .navigation
            .lock()
            .expect("navigation lock poisoned");
        initialize_navigation_for_start(&mut navigation, cached_selected_id, gen);
    }

    // 4. Spawn async discovery driver thread
    let function = Function::get_web(0, genre, discovery_type, format, recommended_type);
    let run_driver = Arc::clone(&run);
    let driver_handle = thread::Builder::new()
        .name("Discovery Runtime".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to create discovery Tokio runtime");
            rt.block_on(async move {
                let urls = tokio::spawn(discovery_page_urls_job(Arc::clone(&run_driver), function));
                let albums = tokio::spawn(discovery_load_albums_job(Arc::clone(&run_driver)));
                let tracks = tokio::spawn(discovery_load_tracks_job(run_driver));
                let (u_res, a_res, t_res) = tokio::join!(urls, albums, tracks);
                if let Err(err) = u_res {
                    error!("Discovery URLs task panicked: {err}");
                }
                if let Err(err) = a_res {
                    error!("Discovery albums task panicked: {err}");
                }
                if let Err(err) = t_res {
                    error!("Discovery tracks task panicked: {err}");
                }
            });
        })
        .map_err(|e| {
            error!("Failed to spawn discovery runtime thread: {}", e);
            set_phase(DiscoveryPhase::Uninitialized);
            format!("Worker spawn failed: {}", e)
        })?;

    run.worker_handles
        .lock()
        .expect("worker_handles lock poisoned")
        .push(driver_handle);

    // 5. Finally publish as the current active run
    DISCOVERY
        .current_run
        .lock()
        .expect("current_run lock poisoned")
        .replace(Arc::clone(&run));

    // Open the activation gate to allow workers to begin processing
    run.open_gate();

    Ok(())
}

pub fn set_blacklist(genres: Vec<String>) {
    if let Ok(mut bl) = CLI_BLACKLIST.lock() {
        for g in genres {
            bl.insert(g);
        }
    } else {
        error!("CLI_BLACKLIST lock poisoned");
    }
}

pub fn set_genre_filter_policy(genres: HashSet<String>, mode: GenreFilterMode) {
    if let Ok(mut policy) = GENRE_FILTER_POLICY.lock() {
        *policy = GenreFilterPolicy { genres, mode };
    } else {
        error!("GENRE_FILTER_POLICY lock poisoned");
    }
}

pub fn seek_back(n: usize) {
    let mut navigation = DISCOVERY
        .navigation
        .lock()
        .expect("navigation lock poisoned");
    match seek_back_navigation(&mut navigation, n) {
        SeekBackOutcome::Applied => {
            debug!("Sought back {} tracks, now at {:?}", n, navigation.cursor);
            drop(navigation);
            save_cursor();
        }
        SeekBackOutcome::Queued => {
            debug!("Queued seek back of {} tracks for after synchronization", n);
        }
        SeekBackOutcome::Ignored => {}
    }
}

fn seek_back_navigation(navigation: &mut NavigationState, n: usize) -> SeekBackOutcome {
    if n == 0 {
        return SeekBackOutcome::Ignored;
    }

    match &navigation.phase {
        DiscoveryPhase::Ready | DiscoveryPhase::Exhausted => {
            if navigation_track_id(navigation).is_none() {
                return SeekBackOutcome::Ignored;
            }
            seek_back_from_cursor(
                navigation,
                clamp_seek_back(n),
                startup_heard_prefix_len(navigation),
            );
            SeekBackOutcome::Applied
        }
        DiscoveryPhase::Loading => {
            navigation.pending_seek_back = navigation
                .pending_seek_back
                .saturating_add(clamp_seek_back(n))
                .min(MAX_PENDING_SEEK_BACK);
            SeekBackOutcome::Queued
        }
        DiscoveryPhase::Uninitialized | DiscoveryPhase::Error(_) => SeekBackOutcome::Ignored,
    }
}

fn save_due(last_saved: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last_saved.is_none_or(|last_saved| now.duration_since(last_saved) >= DISCOVERY_SAVE_INTERVAL)
}

fn save_track_cache(cache: &mut TrackCache, persistence_enabled: bool) -> bool {
    if !persistence_enabled {
        return false;
    }
    let canonical_path = match cache.get_metadata_mut().path.clone() {
        Some(path) => path,
        None => match TrackCache::canonical_path() {
            Ok(path) => path,
            Err(error) => {
                warn!(error = %error, "Failed to locate discovery cache directory");
                return false;
            }
        },
    };
    match crate::persistent_files::save_savefile_cache(
        &canonical_path,
        cache,
        TrackCache::get_version(),
    ) {
        Ok(()) => true,
        Err(error) => {
            warn!(
                path = %canonical_path.display(),
                error = %error,
                "Failed to save track cache navigation"
            );
            false
        }
    }
}

fn save_navigation(force: bool) {
    let now = std::time::Instant::now();
    let mut last_save = match LAST_DISCOVERY_SAVE.lock() {
        Ok(last_save) => last_save,
        Err(_) => {
            debug!("Failed to lock discovery save timer (poisoned)");
            return;
        }
    };
    if !force && !save_due(*last_save, now) {
        return;
    }

    let snapshot = DISCOVERY
        .navigation
        .lock()
        .ok()
        .map(|navigation| (navigation.selected_id, isize::from(navigation.cursor)));
    let Some((selected_id, cursor)) = snapshot else {
        debug!("Failed to lock navigation for cursor save (poisoned)");
        return;
    };
    let saved = if let Ok(mut tc) = DATA_CACHE.lock() {
        update_navigation_cache(&mut tc, selected_id, cursor);
        save_track_cache(&mut tc, DATA_CACHE_PERSISTENCE_ENABLED.load(SeqCst))
    } else {
        debug!("Failed to lock data cache for cursor save (poisoned)");
        false
    };

    if saved {
        *last_save = Some(now);
    }
}

fn update_navigation_cache(cache: &mut TrackCache, selected_id: Option<TrackID>, cursor: isize) {
    cache.selected_id = selected_id;
    cache.cursor = cursor;
    cache.last_save_date = Some(Local::now().date_naive().to_string());
}

pub fn save_cursor() {
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
    save_navigation(true);
}

/// Persist navigation and listen state at most once per coalescing interval.
/// The final shutdown calls use [`save_cursor`] so they always force a save.
pub fn save_cache_if_due() {
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
    save_navigation(false);
}

#[derive(Default, PartialEq, Eq, Clone, Debug)]
pub struct Entry {
    pub name: Arc<str>,
    pub artist: Arc<str>,
    pub album_name: Arc<str>,
    pub album_art_url: Option<Arc<str>>,
    pub url: Arc<str>,
    pub genre: Option<Arc<str>>,
    pub secondary_tag: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSelection {
    pub track_id: TrackID,
    pub entry: Entry,
}

impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!(
            "{}\n {} by {}",
            self.name, self.artist, self.album_name
        ))
    }
}

fn get_entry(track_id: TrackID) -> Option<Entry> {
    let run_guard = DISCOVERY.current_run.lock().ok()?;
    let run = run_guard.as_ref()?;
    entry_from_run(run, track_id)
}

fn entry_from_run(run: &DiscoveryRun, track_id: TrackID) -> Option<Entry> {
    run.entry_cache
        .get(&track_id)
        .map(|entry| entry.clone())
        .or_else(|| {
            let album_id = *run.track_locations.get(&track_id)?;
            let album = run.album_map.get(&album_id)?;
            let track = album.tracks.get(&track_id)?;
            let metadata = album_metadata_tags(album.tags.as_deref());
            Some(Entry {
                name: Arc::clone(&track.name),
                artist: Arc::clone(&album.artist),
                album_name: Arc::clone(&album.name),
                album_art_url: album.album_art_url.clone(),
                url: Arc::clone(&track.url),
                genre: metadata.genre,
                secondary_tag: metadata.secondary_tag,
            })
        })
}

fn selection_from_run(run: &DiscoveryRun, track_id: TrackID) -> Option<TrackSelection> {
    Some(TrackSelection {
        track_id,
        entry: entry_from_run(run, track_id)?,
    })
}

/// Persist heard state for the track actually committed to the playback
/// source. Navigation selection may advance before asynchronous preparation
/// commits, so callers must pass the source's stable track identity.
pub fn mark_track_heard(track_id: TrackID) -> Option<()> {
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().ok()?;
    let run_guard = DISCOVERY.current_run.lock().ok()?;
    let album_id = run_guard
        .as_ref()
        .and_then(|run| run.track_locations.get(&track_id).map(|id| *id));

    if let Some(album_id) = album_id {
        if let Some(mut listens) = ALBUM_LISTENS.get_mut(&album_id) {
            listens.insert(track_id);
        }
    }

    let mut cache = if let Ok(cache) = DATA_CACHE.lock() {
        cache
    } else {
        debug!("Failed to lock data cache (poisoned)");
        return None;
    };
    cache.track_ids.insert(track_id);
    if let (Some(run), Some(album_id)) = (run_guard.as_ref(), album_id) {
        let complete = run
            .album_valid_tracks
            .get(&album_id)
            .and_then(|valid| {
                ALBUM_LISTENS
                    .get(&album_id)
                    .map(|listens| listened_album_is_complete(&valid, &listens))
            })
            .unwrap_or(false);
        if complete {
            cache.album_ids.insert(album_id);
        }
    }
    drop(cache);
    drop(run_guard);
    persist_track_classification();
    request_refill();
    Some(())
}

fn persist_track_classification() {
    if let Ok(mut cache) = DATA_CACHE.lock() {
        let _ = save_track_cache(&mut cache, DATA_CACHE_PERSISTENCE_ENABLED.load(SeqCst));
    } else {
        debug!("Failed to lock data cache for track classification save (poisoned)");
    }
}

/// Wake discovery workers after consumption or navigation changes capacity.
pub fn request_refill() {
    let run = DISCOVERY
        .current_run
        .lock()
        .ok()
        .and_then(|run| run.clone());
    let Some(run) = run else { return };
    run.refill_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
}

pub fn take_did_track_reset() -> Option<bool> {
    let mut navigation = DISCOVERY.navigation.lock().ok()?;
    take_startup_restore_reset(&mut navigation)
}

fn take_startup_restore_reset(navigation: &mut NavigationState) -> Option<bool> {
    let did_reset = navigation.restore_did_reset.take();
    if did_reset.is_some() {
        navigation.startup_saved_id = None;
        navigation.startup_heard_prefix_len = None;
    }
    did_reset
}

/// Returns the current discovery phase for TUI status display.
pub fn phase() -> Option<DiscoveryPhase> {
    let navigation = DISCOVERY.navigation.lock().ok()?;
    Some(navigation.phase.clone())
}

pub fn current_selection() -> Option<TrackSelection> {
    let navigation = DISCOVERY.navigation.lock().ok()?;
    let track_id = ready_selection_track_id(&navigation)?;
    drop(navigation);
    let run_guard = DISCOVERY.current_run.lock().ok()?;
    selection_from_run(run_guard.as_ref()?, track_id)
}

pub fn current_generation() -> u64 {
    GENERATION.load(SeqCst)
}

pub fn same_album_next_selection(
    current_id: TrackID,
    current_entry: &Entry,
) -> Option<(u64, TrackSelection)> {
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().ok()?;
    let navigation = DISCOVERY.navigation.lock().ok()?;
    let run_guard = DISCOVERY.current_run.lock().ok()?;
    let run = run_guard.as_ref()?;
    same_album_next_selection_in(
        &navigation,
        run,
        GENERATION.load(SeqCst),
        current_id,
        current_entry,
    )
}

fn same_album_next_selection_in(
    navigation: &NavigationState,
    run: &DiscoveryRun,
    active_generation: u64,
    current_id: TrackID,
    current_entry: &Entry,
) -> Option<(u64, TrackSelection)> {
    let generation = navigation.current_generation;
    if generation == 0
        || active_generation != generation
        || run.generation != generation
        || run.stop_workers.load(Relaxed)
    {
        return None;
    }
    if navigation.pending_next || navigation.selected_id != Some(current_id) {
        return None;
    }
    if ready_selection_track_id(navigation) != Some(current_id) {
        return None;
    }
    let next_cursor = navigation
        .cursor
        .next(navigation.unheard_queue.len(), navigation.heard_queue.len())?;
    let next_id = navigation_track_id_at(navigation, next_cursor)?;
    if next_id == current_id {
        return None;
    }
    let current_album_id = run.track_locations.get(&current_id).map(|id| *id)?;
    let next_album_id = run.track_locations.get(&next_id).map(|id| *id)?;
    if current_album_id != next_album_id {
        return None;
    }
    let current_discovery_entry = run
        .entry_cache
        .get(&current_id)
        .map(|entry| entry.clone())?;
    if &current_discovery_entry != current_entry {
        return None;
    }
    let next_entry = run.entry_cache.get(&next_id).map(|entry| entry.clone())?;
    Some((
        generation,
        TrackSelection {
            track_id: next_id,
            entry: next_entry,
        },
    ))
}

fn ready_selection_track_id(navigation: &NavigationState) -> Option<TrackID> {
    if navigation.pending_next
        || !matches!(
            navigation.phase,
            DiscoveryPhase::Ready | DiscoveryPhase::Exhausted
        )
    {
        return None;
    }
    navigation_track_id(navigation)
}

pub fn next_selection() -> Option<TrackSelection> {
    let mut navigation = DISCOVERY.navigation.lock().ok()?;
    let track_id = match request_next_navigation(&mut navigation) {
        Some(track_id) => track_id,
        None => {
            drop(navigation);
            request_refill();
            return None;
        }
    };
    drop(navigation);
    request_refill();
    let run_guard = DISCOVERY.current_run.lock().ok()?;
    selection_from_run(run_guard.as_ref()?, track_id)
}

pub fn previous_selection() -> Option<TrackSelection> {
    previous_selection_with_entry()
}

fn previous_selection_with_entry() -> Option<TrackSelection> {
    // Publishing a refill takes this lock too, so a track cannot be added to
    // either queue between the ID snapshot and the classification update.
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().ok()?;
    let (previous_cursor, current_cursor, departing_id, arriving_id) = {
        let navigation = DISCOVERY.navigation.lock().ok()?;
        let (previous_cursor, departing_id, arriving_id) = previous_ids(&navigation)?;
        (
            previous_cursor,
            navigation.cursor,
            departing_id,
            arriving_id,
        )
    };

    let (run, selection, track_albums) = {
        let run_guard = DISCOVERY.current_run.lock().ok()?;
        let run = Arc::clone(run_guard.as_ref()?);
        let selection = selection_from_run(&run, arriving_id)?;
        let ids = if departing_id == arriving_id {
            vec![arriving_id]
        } else {
            vec![departing_id, arriving_id]
        };
        let track_albums = ids
            .into_iter()
            .map(|track_id| {
                let album_id = *run.track_locations.get(&track_id)?;
                run.album_map.get(&album_id)?.tracks.get(&track_id)?;
                Some((track_id, album_id))
            })
            .collect::<Option<Vec<_>>>()?;
        (run, selection, track_albums)
    };

    {
        let mut navigation = DISCOVERY.navigation.lock().ok()?;
        if navigation.cursor != current_cursor
            || navigation.selected_id != Some(departing_id)
            || previous_ids(&navigation) != Some((previous_cursor, departing_id, arriving_id))
        {
            return None;
        }
        let mut cache = DATA_CACHE.lock().ok()?;
        if !select_previous_without_reordering(&mut navigation, departing_id, arriving_id) {
            return None;
        }
        unmark_listened_tracks(
            &track_albums,
            &ALBUM_LISTENS,
            &run.album_valid_tracks,
            &mut cache,
        );
    }

    save_navigation(true);
    drop(_lifecycle_lock);
    request_refill();
    Some(selection)
}

fn previous_ids(navigation: &NavigationState) -> Option<(NavigationCursor, TrackID, TrackID)> {
    let departing_id = navigation_track_id(navigation)?;
    let previous_cursor = navigation
        .cursor
        .prev(navigation.unheard_queue.len(), navigation.heard_queue.len())?;
    let arriving_id = navigation_track_id_at(navigation, previous_cursor)?;
    Some((previous_cursor, departing_id, arriving_id))
}

fn select_previous_without_reordering(
    navigation: &mut NavigationState,
    departing_id: TrackID,
    arriving_id: TrackID,
) -> bool {
    if navigation.selected_id != Some(departing_id)
        || navigation_track_id(navigation) != Some(departing_id)
    {
        return false;
    }
    let Some((previous_cursor, actual_departing_id, actual_arriving_id)) = previous_ids(navigation)
    else {
        return false;
    };
    if actual_departing_id != departing_id || actual_arriving_id != arriving_id {
        return false;
    }

    // Keep the live list positions stable. The persistent heard classification
    // changes below, and discovery rebuilds the queues with that classification
    // on the next run.
    navigation.cursor = previous_cursor;
    set_navigation_selection(navigation, Some(arriving_id));
    reset_pending_next(navigation);
    true
}

pub fn set_phase(phase: DiscoveryPhase) {
    if let Ok(mut navigation) = DISCOVERY.navigation.lock() {
        navigation.phase = phase;
    } else {
        debug!("Failed to lock navigation to set phase (poisoned)");
    }
}

fn set_phase_if_current(run: &DiscoveryRun, generation: u64, phase: DiscoveryPhase) {
    let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");
    if !run_is_current(run, generation) {
        return;
    }
    set_phase(phase);
}

pub struct DiscoveryMetrics {
    pub album_urls: usize,
    pub album_queue: usize,
    pub albums_total: usize,
    pub unheard_count: usize,
    pub heard_count: usize,
    pub phase: DiscoveryPhase,
}

pub fn get_metrics() -> DiscoveryMetrics {
    let (album_urls, album_queue, albums_total) = {
        let run_lock = DISCOVERY.current_run.lock().unwrap();
        let run = run_lock.as_ref();
        (
            run.map(|r| r.album_url_queued.load(Relaxed)).unwrap_or(0),
            run.map(|r| r.album_queued.load(Relaxed)).unwrap_or(0),
            run.map(|r| r.album_map.len()).unwrap_or(0),
        )
    };
    let navigation = DISCOVERY.navigation.lock().unwrap();
    DiscoveryMetrics {
        album_urls,
        album_queue,
        albums_total,
        unheard_count: navigation.unheard_queue.len(),
        heard_count: navigation.heard_queue.len(),
        phase: navigation.phase.clone(),
    }
}

fn join_run(run: Arc<DiscoveryRun>) {
    let handles_to_join = if let Ok(mut handles) = run.worker_handles.lock() {
        std::mem::take(&mut *handles)
    } else {
        Vec::new()
    };

    for handle in handles_to_join {
        if handle.join().is_err() {
            warn!("Internal thread error on join");
        }
    }
}

pub fn stop() {
    let _transition_lock = DISCOVERY
        .transition
        .lock()
        .expect("transition lock poisoned");
    let run_to_join = {
        let _lifecycle_lock = DISCOVERY.lifecycle.lock().expect("Lifecycle lock poisoned");

        let run = DISCOVERY
            .current_run
            .lock()
            .expect("current_run lock poisoned")
            .take();
        if let Some(ref active_run) = run {
            active_run.request_stop();
        }

        if let Ok(mut navigation) = DISCOVERY.navigation.lock() {
            reset_pending_next(&mut navigation);
            if run.is_some() {
                navigation.phase = DiscoveryPhase::Uninitialized;
            }
        }

        run
    };

    if let Some(run) = run_to_join {
        join_run(run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bandcamp::models::Track;
    use std::fs;
    use tempfile::tempdir;

    fn genre_policy(genres: &[&str], mode: GenreFilterMode) -> GenreFilterPolicy {
        GenreFilterPolicy {
            genres: genres.iter().map(|genre| (*genre).to_owned()).collect(),
            mode,
        }
    }

    #[test]
    fn cli_blacklist_takes_precedence_over_saved_genre_policy() {
        let cli_blacklist = ["ambient".to_owned()].into_iter().collect();
        let whitelist = genre_policy(&["ambient"], GenreFilterMode::Whitelist);

        assert!(!album_is_excluded(
            Some("Ambient electronic"),
            &HashSet::new(),
            &whitelist
        ));
        assert!(album_is_excluded(
            Some("Ambient electronic"),
            &cli_blacklist,
            &whitelist
        ));
    }

    #[test]
    fn saved_genre_aliases_match_in_both_filter_modes_but_cli_remains_literal() {
        let aliases = [
            ("hip-hop-rap", "hip-hop/rap"),
            ("r-b-soul", "r&b/soul"),
            ("spoken-word", "spoken word"),
        ];
        let no_cli_filters = HashSet::new();

        for (saved_genre, album_tag) in aliases {
            for (selected, tag) in [(saved_genre, album_tag), (album_tag, saved_genre)] {
                assert!(album_is_excluded(
                    Some(tag),
                    &no_cli_filters,
                    &genre_policy(&[selected], GenreFilterMode::Blacklist),
                ));
                assert!(!album_is_excluded(
                    Some(tag),
                    &no_cli_filters,
                    &genre_policy(&[selected], GenreFilterMode::Whitelist),
                ));
            }
        }
        assert!(!matches_genre_filter(
            Some("hip-hop/rap"),
            &["hip-hop-rap".to_owned()].into_iter().collect()
        ));

        let cli_spoken_word = ["spoken-word".to_owned()].into_iter().collect();
        assert!(!matches_genre_filter(Some("spoken word"), &cli_spoken_word));
        assert!(!album_is_excluded(
            Some("spoken word"),
            &cli_spoken_word,
            &genre_policy(&[], GenreFilterMode::Blacklist),
        ));
    }

    #[test]
    fn empty_saved_genre_set_is_unrestricted_in_both_modes() {
        let no_cli_filters = HashSet::new();
        for mode in [GenreFilterMode::Blacklist, GenreFilterMode::Whitelist] {
            let policy = genre_policy(&[], mode);
            assert!(!album_is_excluded(
                Some("ambient rock"),
                &no_cli_filters,
                &policy
            ));
            assert!(!album_is_excluded(None, &no_cli_filters, &policy));
        }
    }

    #[test]
    fn blacklist_matches_selected_substrings_case_insensitively() {
        let no_cli_filters = HashSet::new();
        let policy = genre_policy(&["rock"], GenreFilterMode::Blacklist);

        assert!(album_is_excluded(
            Some("Post-Rock / Experimental"),
            &no_cli_filters,
            &policy
        ));
        assert!(!album_is_excluded(
            Some("ambient electronic"),
            &no_cli_filters,
            &policy
        ));
    }

    #[test]
    fn whitelist_keeps_matching_tags_and_excludes_nonmatching_tags() {
        let no_cli_filters = HashSet::new();
        let policy = genre_policy(&["jazz"], GenreFilterMode::Whitelist);

        assert!(!album_is_excluded(
            Some("Nu-Jazz"),
            &no_cli_filters,
            &policy
        ));
        assert!(album_is_excluded(
            Some("ambient electronic"),
            &no_cli_filters,
            &policy
        ));
    }

    #[test]
    fn missing_tags_pass_blacklist_and_unrestricted_but_fail_nonempty_whitelist() {
        let no_cli_filters = HashSet::new();
        assert!(!album_is_excluded(
            None,
            &no_cli_filters,
            &genre_policy(&["rock"], GenreFilterMode::Blacklist)
        ));
        assert!(!album_is_excluded(
            None,
            &no_cli_filters,
            &genre_policy(&[], GenreFilterMode::Whitelist)
        ));
        assert!(album_is_excluded(
            None,
            &no_cli_filters,
            &genre_policy(&["rock"], GenreFilterMode::Whitelist)
        ));
    }

    fn old_generated_cache_name() -> String {
        let module_path = module_path!()
            .strip_suffix("::tests")
            .expect("test module path includes tests");
        let mut name =
            module_path.replace("::", ".") + "." + &localsavefile::sanitize("TrackCache");
        name.make_ascii_lowercase();
        name.retain(|character| !character.is_whitespace());
        localsavefile::sanitize(name)
    }

    #[test]
    fn discovery_cache_filename_migration_preserves_v3_state_and_source() {
        assert_eq!(
            old_generated_cache_name(),
            "bandmix.bandmix.discovery.trackcache"
        );
        assert_eq!(TrackCache::get_struct_name(), "discovery_cache");
        assert_eq!(TrackCache::get_version(), 3);

        let directory = tempdir().unwrap();
        let legacy_path = directory.path().join(LEGACY_DISCOVERY_CACHE_FILENAME);
        let canonical_path = directory.path().join("discovery_cache.bin");
        let original = TrackCache {
            track_ids: [11, 22, 33].into_iter().collect(),
            album_ids: [7, 8].into_iter().collect(),
            selected_id: Some(22),
            cursor: 4,
            last_save_date: Some("2026-10-07".into()),
            ..TrackCache::default()
        };
        original.save_file(legacy_path.to_str().unwrap()).unwrap();
        let original_bytes = fs::read(&legacy_path).unwrap();

        assert!(migrate_legacy_cache(&legacy_path, &canonical_path));
        let mut loaded = TrackCache::default();
        loaded.load_file(canonical_path.to_str().unwrap()).unwrap();
        assert_eq!(loaded.track_ids, original.track_ids);
        assert_eq!(loaded.album_ids, original.album_ids);
        assert_eq!(loaded.selected_id, Some(22));
        assert_eq!(loaded.cursor, 4);
        assert_eq!(loaded.last_save_date, Some("2026-10-07".into()));
        loaded.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        loaded.selected_id = Some(33);
        assert!(save_track_cache(&mut loaded, true));

        assert_ne!(fs::read(&canonical_path).unwrap(), original_bytes);
        assert_eq!(fs::read(&legacy_path).unwrap(), original_bytes);
    }

    #[test]
    fn failed_discovery_cache_migration_disables_saves_until_retry_succeeds() {
        let directory = tempdir().unwrap();
        let legacy_path = directory.path().join(LEGACY_DISCOVERY_CACHE_FILENAME);
        let blocked_parent = directory.path().join("canonical-parent");
        fs::write(&blocked_parent, b"block canonical directory creation").unwrap();
        let canonical_path = blocked_parent.join("discovery_cache.bin");
        let original = TrackCache {
            track_ids: [11, 22, 33].into_iter().collect(),
            album_ids: [7, 8].into_iter().collect(),
            selected_id: Some(22),
            cursor: 4,
            last_save_date: Some("2026-10-07".into()),
            ..TrackCache::default()
        };
        original.save_file(legacy_path.to_str().unwrap()).unwrap();
        let original_bytes = fs::read(&legacy_path).unwrap();

        let persistence_enabled = migrate_legacy_cache(&legacy_path, &canonical_path);
        assert!(!persistence_enabled);
        let mut in_memory_cache = TrackCache {
            selected_id: Some(99),
            ..TrackCache::default()
        };
        assert!(!save_track_cache(&mut in_memory_cache, persistence_enabled));
        assert!(!canonical_path.exists());
        assert_eq!(fs::read(&legacy_path).unwrap(), original_bytes);

        fs::remove_file(&blocked_parent).unwrap();
        fs::create_dir(&blocked_parent).unwrap();
        let persistence_enabled = migrate_legacy_cache(&legacy_path, &canonical_path);
        assert!(persistence_enabled);
        let mut restored = TrackCache::default();
        restored
            .load_file(canonical_path.to_str().unwrap())
            .unwrap();
        assert_eq!(restored.track_ids, original.track_ids);
        assert_eq!(restored.album_ids, original.album_ids);
        assert_eq!(restored.selected_id, Some(22));
        assert_eq!(restored.cursor, 4);
        assert_eq!(restored.last_save_date, Some("2026-10-07".into()));

        restored.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        restored.selected_id = Some(33);
        assert!(save_track_cache(&mut restored, persistence_enabled));
        assert_ne!(fs::read(&canonical_path).unwrap(), original_bytes);
        assert_eq!(fs::read(&legacy_path).unwrap(), original_bytes);
    }

    #[test]
    fn track_cache_atomic_save_rotates_backup_recovers_and_reads_previous_formats() {
        #[derive(savefile::prelude::Savefile)]
        struct LegacyV2TrackCache {
            #[savefile_versions = "..1"]
            last_cursor: savefile::Removed<usize>,
            track_ids: HashSet<u32>,
            #[savefile_versions = "1.."]
            album_ids: HashSet<u32>,
            #[savefile_versions = "2.."]
            selected_id: Option<u32>,
            #[savefile_versions = "2.."]
            cursor: isize,
        }

        let directory = tempdir().unwrap();
        let canonical_path = directory.path().join("discovery_cache.bin");
        let legacy_path = directory.path().join(LEGACY_DISCOVERY_CACHE_FILENAME);
        let backup_path = crate::persistent_files::backup_path(&canonical_path);

        // Previously-written v2 format loads cleanly into v3 TrackCache.
        let v2 = LegacyV2TrackCache {
            last_cursor: savefile::Removed::new(),
            track_ids: [101, 102].into_iter().collect(),
            album_ids: [55].into_iter().collect(),
            selected_id: Some(102),
            cursor: -2,
        };
        let mut v2_bytes = Vec::new();
        savefile::save_compressed(&mut v2_bytes, 2, &v2).unwrap();
        fs::write(&legacy_path, &v2_bytes).unwrap();

        let (mut loaded, persistence_enabled) =
            TrackCache::load_from_paths(&canonical_path, &legacy_path);
        assert!(persistence_enabled);
        assert_eq!(loaded.track_ids, [101, 102].into_iter().collect());
        assert_eq!(loaded.album_ids, [55].into_iter().collect());
        assert_eq!(loaded.selected_id, Some(102));
        assert_eq!(loaded.cursor, -2);
        assert_eq!(loaded.last_save_date, None);
        assert!(!canonical_path.exists());
        assert_eq!(fs::read(&legacy_path).unwrap(), v2_bytes);

        // Save via production save_track_cache path -> atomic write + backup seed, no held handles.
        loaded.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        loaded.last_save_date = Some("2026-12-03".into());
        assert!(save_track_cache(&mut loaded, true));
        assert!(loaded
            .__place_localsavefile_above_any_derives
            .file
            .is_none());
        assert!(loaded
            .__place_localsavefile_above_any_derives
            .reader
            .is_none());
        let first_bytes = fs::read(&canonical_path).unwrap();
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);

        // Readable by LocalSaveFileCommon::load_file as well.
        let mut via_common = TrackCache::default();
        via_common
            .load_file(canonical_path.to_str().unwrap())
            .unwrap();
        assert_eq!(via_common.selected_id, Some(102));
        assert_eq!(via_common.last_save_date.as_deref(), Some("2026-12-03"));

        // Second save rotates first_bytes into .bin.bak.
        loaded.selected_id = Some(205);
        loaded.track_ids.insert(205);
        assert!(save_track_cache(&mut loaded, true));
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);

        // Corrupt primary recovers .bin.bak (not legacy) and preserves good backup on next save.
        fs::write(&canonical_path, b"corrupt-track-cache").unwrap();
        let (mut recovered, recovered_persistence) =
            TrackCache::load_from_paths(&canonical_path, &legacy_path);
        assert!(recovered_persistence);
        assert_eq!(recovered.selected_id, Some(102));
        assert_eq!(recovered.last_save_date.as_deref(), Some("2026-12-03"));

        recovered.__place_localsavefile_above_any_derives.path = Some(canonical_path.clone());
        recovered.selected_id = Some(309);
        assert!(save_track_cache(&mut recovered, true));
        assert_eq!(fs::read(&backup_path).unwrap(), first_bytes);
        assert_eq!(fs::read(&legacy_path).unwrap(), v2_bytes);
    }

    #[test]
    fn working_set_capacity_is_strict_and_rolls_after_consumption() {
        assert_eq!(available_unheard_capacity(0, 3), 3);
        assert_eq!(available_unheard_capacity(3, 3), 0);
        assert_eq!(available_unheard_capacity(2, 3), 1);
    }

    #[test]
    fn zero_track_limit_is_unbounded_for_compatibility() {
        assert_eq!(available_unheard_capacity(100, 0), usize::MAX);
    }

    fn loading_navigation(selected_id: Option<TrackID>) -> NavigationState {
        NavigationState {
            selected_id,
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        }
    }

    fn startup_with_seek_back_order(
        saved_id: Option<TrackID>,
        published: &[(TrackID, bool)],
        seek_back: usize,
        seek_while_loading: bool,
    ) -> NavigationState {
        let mut navigation = NavigationState::default();
        initialize_navigation_for_start(&mut navigation, saved_id, 7);

        if seek_while_loading {
            assert_eq!(
                seek_back_navigation(&mut navigation, seek_back),
                if seek_back == 0 {
                    SeekBackOutcome::Ignored
                } else {
                    SeekBackOutcome::Queued
                }
            );
            assert!(publish_classified_tracks(
                &mut navigation,
                published.iter().copied(),
                7,
            ));
        } else {
            assert!(publish_classified_tracks(
                &mut navigation,
                published.iter().copied(),
                7,
            ));
            assert_eq!(
                seek_back_navigation(&mut navigation, seek_back),
                if seek_back == 0 {
                    SeekBackOutcome::Ignored
                } else {
                    SeekBackOutcome::Applied
                }
            );
        }

        navigation
    }

    #[test]
    fn one_batch_resumes_saved_track_when_it_is_first_unheard() {
        let mut navigation = loading_navigation(Some(2));

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false), (3, false)],
            7,
        ));

        assert_eq!(navigation.heard_queue, vec![1]);
        assert_eq!(navigation.unheard_queue, vec![2, 3]);
        assert_eq!(ready_selection_track_id(&navigation), Some(2));
        assert_eq!(navigation.restore_did_reset, Some(false));
    }

    #[test]
    fn seek_back_from_saved_first_unheard_to_heard_history_reports_reset() {
        let mut navigation = loading_navigation(Some(2));
        navigation.pending_seek_back = 1;

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false), (3, false)],
            7,
        ));

        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.cursor.list(), ListKind::Heard);
        assert_eq!(navigation.cursor.index(), 0);
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn seek_back_from_first_unheard_to_saved_track_allows_cached_seek() {
        let mut navigation = loading_navigation(Some(1));
        navigation.pending_seek_back = 1;

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false), (3, false)],
            7,
        ));

        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.cursor.list(), ListKind::Heard);
        assert_eq!(navigation.cursor.index(), 0);
        assert_eq!(navigation.restore_did_reset, Some(false));
    }

    #[test]
    fn saved_first_unheard_without_seek_back_keeps_cached_seek() {
        let mut navigation = loading_navigation(Some(2));

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false), (3, false)],
            7,
        ));

        assert_eq!(navigation.selected_id, Some(2));
        assert_eq!(navigation.cursor.list(), ListKind::Unheard);
        assert_eq!(navigation.cursor.index(), 0);
        assert_eq!(navigation.restore_did_reset, Some(false));
    }

    #[test]
    fn immediate_and_deferred_seek_back_from_saved_first_unheard_agree() {
        let published = [(1, true), (2, false), (3, false)];
        let immediate = startup_with_seek_back_order(Some(2), &published, 1, false);
        let deferred = startup_with_seek_back_order(Some(2), &published, 1, true);

        assert_eq!(immediate, deferred);
        assert_eq!(immediate.selected_id, Some(1));
        assert_eq!(immediate.restore_did_reset, Some(true));
    }

    #[test]
    fn immediate_and_deferred_seek_back_to_saved_track_allow_cached_seek() {
        let published = [(1, true), (2, false), (3, false)];
        let immediate = startup_with_seek_back_order(Some(1), &published, 1, false);
        let deferred = startup_with_seek_back_order(Some(1), &published, 1, true);

        assert_eq!(immediate, deferred);
        assert_eq!(immediate.selected_id, Some(1));
        assert_eq!(immediate.restore_did_reset, Some(false));
    }

    #[test]
    fn zero_seek_back_does_not_change_startup_state_in_either_timing_order() {
        let mut loading = NavigationState::default();
        initialize_navigation_for_start(&mut loading, Some(2), 7);
        let before_loading_seek = loading.clone();
        assert_eq!(
            seek_back_navigation(&mut loading, 0),
            SeekBackOutcome::Ignored
        );
        assert_eq!(loading, before_loading_seek);

        let published = [(1, true), (2, false), (3, false)];
        let mut ready = startup_with_seek_back_order(Some(2), &published, 0, false);
        let before_ready_seek = ready.clone();
        assert_eq!(
            seek_back_navigation(&mut ready, 0),
            SeekBackOutcome::Ignored
        );
        assert_eq!(ready, before_ready_seek);

        let deferred = startup_with_seek_back_order(Some(2), &published, 0, true);
        let immediate = startup_with_seek_back_order(Some(2), &published, 0, false);
        assert_eq!(deferred, immediate);
    }

    #[test]
    fn startup_seek_back_uses_only_heard_prefix_in_same_batch_or_later_batch() {
        let mut same_batch = NavigationState::default();
        initialize_navigation_for_start(&mut same_batch, Some(2), 7);
        assert_eq!(
            seek_back_navigation(&mut same_batch, 1),
            SeekBackOutcome::Queued
        );
        assert_eq!(
            seek_back_navigation(&mut same_batch, 1),
            SeekBackOutcome::Queued
        );
        assert!(publish_classified_tracks(
            &mut same_batch,
            [(1, true), (2, false), (3, true)],
            7,
        ));

        let mut split_batches = NavigationState::default();
        initialize_navigation_for_start(&mut split_batches, Some(2), 7);
        assert!(publish_classified_tracks(
            &mut split_batches,
            [(1, true), (2, false)],
            7,
        ));
        assert_eq!(
            seek_back_navigation(&mut split_batches, 1),
            SeekBackOutcome::Applied
        );
        assert!(publish_classified_tracks(
            &mut split_batches,
            [(3, true)],
            7
        ));
        assert_eq!(same_batch.selected_id, Some(1));
        assert_eq!(split_batches.selected_id, Some(1));
        assert_eq!(same_batch.restore_did_reset, Some(true));
        assert_eq!(split_batches.restore_did_reset, Some(true));
    }

    #[test]
    fn later_heard_batches_do_not_expand_startup_seek_back_prefix() {
        let mut navigation = NavigationState::default();
        initialize_navigation_for_start(&mut navigation, Some(2), 7);
        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false)],
            7,
        ));
        assert_eq!(navigation.startup_heard_prefix_len, Some(1));
        assert!(publish_classified_tracks(&mut navigation, [(3, true)], 7));

        assert_eq!(
            seek_back_navigation(&mut navigation, 1),
            SeekBackOutcome::Applied
        );

        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn startup_next_updates_reset_before_initial_load_commits() {
        // Saved B, startup selects A. Nexting back onto B restores the saved
        // identity even though discovery order puts A first.
        let mut saved_next = NavigationState::default();
        initialize_navigation_for_start(&mut saved_next, Some(2), 7);
        assert!(publish_classified_tracks(
            &mut saved_next,
            [(1, false), (2, false)],
            7,
        ));
        assert_eq!(saved_next.restore_did_reset, Some(true));
        assert_eq!(request_next_navigation(&mut saved_next), Some(2));
        assert_eq!(saved_next.restore_did_reset, Some(false));

        // Saved A, startup selects B. Next and then Previous return to A; both
        // transitions contribute to the final startup identity.
        let mut previous_to_saved = NavigationState::default();
        initialize_navigation_for_start(&mut previous_to_saved, Some(1), 7);
        assert!(publish_classified_tracks(
            &mut previous_to_saved,
            [(2, false), (1, false)],
            7,
        ));
        assert_eq!(previous_to_saved.restore_did_reset, Some(true));
        assert_eq!(request_next_navigation(&mut previous_to_saved), Some(1));
        assert_eq!(previous_to_saved.restore_did_reset, Some(false));
        assert!(select_previous_without_reordering(
            &mut previous_to_saved,
            1,
            2
        ));
        assert_eq!(previous_to_saved.selected_id, Some(2));
        assert_eq!(previous_to_saved.restore_did_reset, Some(true));

        // Previous from the first startup candidate can choose its earlier
        // heard neighbor even before a separate Next action.
        let mut previous_from_first = NavigationState::default();
        initialize_navigation_for_start(&mut previous_from_first, Some(1), 7);
        assert!(publish_classified_tracks(
            &mut previous_from_first,
            [(1, true), (2, false)],
            7,
        ));
        assert_eq!(previous_from_first.restore_did_reset, Some(true));
        assert!(select_previous_without_reordering(
            &mut previous_from_first,
            2,
            1
        ));
        assert_eq!(previous_from_first.selected_id, Some(1));
        assert_eq!(previous_from_first.restore_did_reset, Some(false));

        let mut queued_saved_next = NavigationState::default();
        initialize_navigation_for_start(&mut queued_saved_next, Some(2), 7);
        assert!(publish_classified_tracks(
            &mut queued_saved_next,
            [(1, false)],
            7
        ));
        assert_eq!(request_next_navigation(&mut queued_saved_next), None);
        assert!(queued_saved_next.pending_next);
        let mut pending = PendingAlbumTracks {
            album_id: 1,
            track_ids: vec![2],
            next: 0,
        };
        let publication = collect_pending_album_tracks(&pending, 0, 32, |_| false).unwrap();
        let _ = publish_pending_album_tracks(&mut queued_saved_next, &mut pending, publication, 7);
        assert_eq!(queued_saved_next.selected_id, Some(2));
        assert_eq!(queued_saved_next.restore_did_reset, Some(false));
    }

    #[test]
    fn pending_next_updates_startup_reset_when_refill_applies_it() {
        let mut navigation = NavigationState::default();
        initialize_navigation_for_start(&mut navigation, Some(2), 7);
        assert!(publish_classified_tracks(&mut navigation, [(1, false)], 7));
        assert_eq!(navigation.restore_did_reset, Some(true));
        queue_pending_next(&mut navigation);

        let mut pending = PendingAlbumTracks {
            album_id: 1,
            track_ids: vec![2],
            next: 0,
        };
        let publication = collect_pending_album_tracks(&pending, 0, 32, |_| false).unwrap();
        assert!(publish_pending_album_tracks(&mut navigation, &mut pending, publication, 7).1);

        assert_eq!(navigation.unheard_queue, vec![1, 2]);
        assert_eq!(navigation.selected_id, Some(2));
        assert_eq!(navigation.restore_did_reset, Some(false));
        assert!(!navigation.pending_next);
    }

    #[test]
    fn previous_without_reordering_updates_startup_reset() {
        let mut navigation = NavigationState::default();
        initialize_navigation_for_start(&mut navigation, Some(1), 7);
        navigation.heard_queue = vec![10, 11];
        navigation.unheard_queue = vec![20];
        navigation.cursor = NavigationCursor::new(ListKind::Unheard, 0, 1).unwrap();
        navigation.selected_id = Some(20);
        navigation.phase = DiscoveryPhase::Ready;
        navigation.restore_did_reset = Some(true);

        assert!(select_previous_without_reordering(&mut navigation, 20, 11));

        assert_eq!(navigation.heard_queue, vec![10, 11]);
        assert_eq!(navigation.unheard_queue, vec![20]);
        assert_eq!(navigation.selected_id, Some(11));
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn immediate_and_deferred_seek_back_are_capped_to_same_limit() {
        let mut ready = NavigationState {
            selected_id: Some(2000),
            cursor: NavigationCursor::new(ListKind::Unheard, 1500, 2001).unwrap(),
            unheard_queue: (0..=2000).collect(),
            phase: DiscoveryPhase::Ready,
            ..NavigationState::default()
        };
        assert_eq!(
            seek_back_navigation(&mut ready, MAX_PENDING_SEEK_BACK + 100),
            SeekBackOutcome::Applied
        );

        let mut loading = loading_navigation(Some(2000));
        assert_eq!(
            seek_back_navigation(&mut loading, MAX_PENDING_SEEK_BACK + 100),
            SeekBackOutcome::Queued
        );
        assert_eq!(loading.pending_seek_back, MAX_PENDING_SEEK_BACK);
        loading.unheard_queue = (0..=2000).collect();
        loading.cursor = NavigationCursor::new(ListKind::Unheard, 1500, 2001).unwrap();
        let startup_saved_id = loading.selected_id;
        loading.phase = DiscoveryPhase::Ready;
        loading.restore_did_reset = Some(false);
        loading.startup_saved_id = Some(startup_saved_id);
        loading.startup_heard_prefix_len = Some(0);
        apply_pending_seek_back(&mut loading);

        assert_eq!(loading.selected_id, Some(476));
        assert_eq!(ready.selected_id, loading.selected_id);
        assert_eq!(loading.pending_seek_back, 0);
        assert_eq!(ready.cursor, loading.cursor);
    }

    #[test]
    fn exhausted_empty_seek_back_preserves_saved_id_without_queueing() {
        let mut navigation = NavigationState {
            selected_id: Some(42),
            phase: DiscoveryPhase::Exhausted,
            ..NavigationState::default()
        };
        let before = navigation.clone();

        assert_eq!(
            seek_back_navigation(&mut navigation, 1),
            SeekBackOutcome::Ignored
        );

        assert_eq!(navigation, before);
        assert_eq!(ready_selection_track_id(&navigation), None);
    }

    #[test]
    fn exhausted_empty_seek_back_matches_loading_request_after_exhaustion() {
        let mut deferred = NavigationState::default();
        initialize_navigation_for_start(&mut deferred, Some(42), 7);
        assert_eq!(
            seek_back_navigation(&mut deferred, 1),
            SeekBackOutcome::Queued
        );
        finish_navigation(&mut deferred, true);
        let pending_seek_back = deferred.pending_seek_back;

        let mut immediate = NavigationState {
            selected_id: Some(42),
            phase: DiscoveryPhase::Exhausted,
            ..NavigationState::default()
        };
        assert_eq!(
            seek_back_navigation(&mut immediate, 1),
            SeekBackOutcome::Ignored
        );

        assert_eq!(immediate.selected_id, Some(42));
        assert!(!immediate.cursor.is_valid());
        assert_eq!(deferred.selected_id, Some(42));
        assert!(!deferred.cursor.is_valid());
        assert_eq!(deferred.pending_seek_back, pending_seek_back);
        assert_eq!(ready_selection_track_id(&deferred), None);
    }

    #[test]
    fn consuming_startup_reset_clears_identity_before_regular_seek_back() {
        let published = [(1, true), (2, false), (3, false)];
        let mut navigation = startup_with_seek_back_order(Some(2), &published, 0, false);

        assert_eq!(take_startup_restore_reset(&mut navigation), Some(false));
        assert_eq!(navigation.startup_saved_id, None);
        assert_eq!(
            seek_back_navigation(&mut navigation, 1),
            SeekBackOutcome::Applied
        );

        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.restore_did_reset, None);
    }

    #[test]
    fn one_batch_selects_first_unheard_before_later_saved_track() {
        let mut navigation = loading_navigation(Some(3));

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false), (3, false)],
            7,
        ));

        assert_eq!(navigation.heard_queue, vec![1]);
        assert_eq!(navigation.unheard_queue, vec![2, 3]);
        assert_eq!(ready_selection_track_id(&navigation), Some(2));
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn later_batch_cannot_replace_an_already_selected_first_unheard_track() {
        let mut navigation = loading_navigation(Some(3));

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false)],
            7
        ));
        assert!(publish_classified_tracks(&mut navigation, [(3, false)], 7));

        assert_eq!(navigation.heard_queue, vec![1]);
        assert_eq!(navigation.unheard_queue, vec![2, 3]);
        assert_eq!(ready_selection_track_id(&navigation), Some(2));
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn heard_saved_track_is_skipped_for_first_unheard_candidate() {
        let mut navigation = loading_navigation(Some(1));

        assert!(publish_classified_tracks(
            &mut navigation,
            [(1, true), (2, false)],
            7,
        ));

        assert_eq!(navigation.heard_queue, vec![1]);
        assert_eq!(navigation.unheard_queue, vec![2]);
        assert_eq!(ready_selection_track_id(&navigation), Some(2));
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn all_heard_or_empty_terminal_discovery_has_no_playback_selection() {
        let mut all_heard = loading_navigation(Some(7));
        assert!(!publish_classified_tracks(
            &mut all_heard,
            [(7, true), (8, true)],
            7
        ));
        let before_terminal = all_heard.clone();
        finish_navigation(&mut all_heard, true);

        assert_eq!(all_heard.phase, DiscoveryPhase::Exhausted);
        assert_eq!(all_heard.selected_id, Some(7));
        assert!(!all_heard.cursor.is_valid());
        assert_eq!(navigation_track_id(&all_heard), None);
        assert_eq!(ready_selection_track_id(&all_heard), None);
        assert_eq!(all_heard.heard_queue, vec![7, 8]);
        assert_eq!(all_heard.selected_id, before_terminal.selected_id);
        assert_eq!(all_heard.cursor, before_terminal.cursor);

        let mut empty = loading_navigation(Some(42));
        let before_terminal = empty.clone();
        finish_navigation(&mut empty, true);
        assert_eq!(empty.phase, DiscoveryPhase::Exhausted);
        assert_eq!(empty.selected_id, Some(42));
        assert!(!empty.cursor.is_valid());
        assert_eq!(ready_selection_track_id(&empty), None);
        assert_eq!(empty.selected_id, before_terminal.selected_id);
        assert_eq!(empty.cursor, before_terminal.cursor);
    }

    #[test]
    fn publication_after_fetch_error_preserves_error_and_invalid_selection() {
        let error = DiscoveryPhase::Error("fetch failed".into());
        let mut navigation = loading_navigation(Some(7));
        navigation.phase = error.clone();

        assert!(!publish_classified_tracks(&mut navigation, [(8, false)], 7));

        assert_eq!(navigation.phase, error);
        assert_eq!(navigation.unheard_queue, vec![8]);
        assert_eq!(navigation.selected_id, Some(7));
        assert!(!navigation.cursor.is_valid());
        assert_eq!(navigation_track_id(&navigation), None);
        assert_eq!(ready_selection_track_id(&navigation), None);

        finish_navigation(&mut navigation, true);
        assert_eq!(
            navigation.phase,
            DiscoveryPhase::Error("fetch failed".into())
        );
        assert!(!navigation.cursor.is_valid());
        assert_eq!(ready_selection_track_id(&navigation), None);
    }

    #[test]
    fn publication_while_uninitialized_does_not_start_navigation() {
        let mut navigation = NavigationState {
            selected_id: Some(7),
            ..NavigationState::default()
        };

        assert!(!publish_classified_tracks(&mut navigation, [(8, false)], 7));

        assert_eq!(navigation.phase, DiscoveryPhase::Uninitialized);
        assert_eq!(navigation.selected_id, Some(7));
        assert!(!navigation.cursor.is_valid());
        assert_eq!(ready_selection_track_id(&navigation), None);
    }

    #[test]
    fn long_heard_prefix_does_not_consume_restore_window_or_working_set() {
        let mut pending = PendingAlbumTracks {
            album_id: 5,
            track_ids: (1..=110).collect(),
            next: 0,
        };
        let publication = collect_pending_album_tracks(&pending, 0, 32, |track_id| track_id <= 70)
            .expect("the first batch fits the working set");
        assert_eq!(publication.next, 102);
        assert_eq!(publication.published.len(), 102);
        assert_eq!(publication.published[0], (1, true));
        assert_eq!(publication.published[69], (70, true));
        assert_eq!(publication.published[70], (71, false));
        assert_eq!(publication.published[101], (102, false));
        assert_eq!(
            publication
                .published
                .iter()
                .filter(|(_, heard)| !heard)
                .count(),
            32
        );

        let mut navigation = loading_navigation(Some(110));
        let (finished, synchronized) =
            publish_pending_album_tracks(&mut navigation, &mut pending, publication, 7);
        assert!(!finished);
        assert!(synchronized);
        assert_eq!(pending.next, 102);
        assert_eq!(navigation.heard_queue.len(), 70);
        assert_eq!(navigation.unheard_queue, (71..=102).collect::<Vec<_>>());
        assert_eq!(ready_selection_track_id(&navigation), Some(71));
        assert_eq!(navigation.restore_did_reset, Some(true));

        let remaining_capacity = available_unheard_capacity(navigation.unheard_queue.len() - 1, 32);
        assert_eq!(remaining_capacity, 1);
        assert!(!publish_capacity_reached(false, 0, 31, 32));
        assert!(publish_capacity_reached(false, 1, 32, 32));
    }

    #[test]
    fn startup_init_preserves_saved_track_across_date_change() {
        let cache = TrackCache {
            selected_id: Some(42),
            last_save_date: Some("2000-01-01".into()),
            ..TrackCache::default()
        };
        let mut navigation = NavigationState {
            cursor: NavigationCursor::from(9),
            pending_seek_back: 3,
            ..NavigationState::default()
        };

        initialize_navigation_for_start(&mut navigation, cache.selected_id, 11);

        assert_eq!(navigation.selected_id, Some(42));
        assert_eq!(navigation.current_generation, 11);
        assert_eq!(navigation.phase, DiscoveryPhase::Loading);
        assert!(!navigation.cursor.is_valid());
        assert_eq!(navigation.pending_seek_back, 0);
        assert_eq!(cache.last_save_date.as_deref(), Some("2000-01-01"));
    }

    #[test]
    fn track_id_zero_and_loading_next_keep_the_first_candidate_selected() {
        let mut navigation = loading_navigation(Some(0));
        navigation.pending_next = true;
        navigation.pending_next_generation = Some(7);
        navigation.pending_next_expected = Some(0);
        navigation.current_generation = 7;

        assert!(publish_classified_tracks(
            &mut navigation,
            [(0, false), (1, false)],
            7
        ));

        assert_eq!(navigation.selected_id, Some(0));
        assert_eq!(navigation_track_id(&navigation), Some(0));
        assert_eq!(ready_selection_track_id(&navigation), Some(0));
        assert_eq!(navigation.restore_did_reset, Some(false));
        assert!(!navigation.pending_next);
        assert_eq!(
            navigation
                .cursor
                .next(navigation.unheard_queue.len(), navigation.heard_queue.len())
                .and_then(|cursor| navigation_track_id_at(&navigation, cursor)),
            Some(1)
        );
    }

    #[test]
    fn temporary_cache_roundtrip_restores_identity_classification_and_reset_semantics() {
        let directory = tempdir().unwrap();
        let cache_path = directory.path().join("discovery_cache.bin");
        let mut cache = TrackCache {
            track_ids: [1].into_iter().collect(),
            selected_id: Some(2),
            cursor: 0,
            last_save_date: Some("2000-01-01".into()),
            ..TrackCache::default()
        };
        cache.__place_localsavefile_above_any_derives.path = Some(cache_path.clone());
        assert!(save_track_cache(&mut cache, true));

        let mut restored = TrackCache::default();
        restored.load_file(cache_path.to_str().unwrap()).unwrap();
        assert_eq!(restored.selected_id, Some(2));
        assert_eq!(restored.track_ids, [1].into_iter().collect());
        assert_eq!(restored.last_save_date.as_deref(), Some("2000-01-01"));
        assert_eq!(TrackCache::get_version(), 3);

        let mut navigation = NavigationState::default();
        initialize_navigation_for_start(&mut navigation, restored.selected_id, 13);
        let published = [
            (1, track_is_heard(1, &restored)),
            (2, track_is_heard(2, &restored)),
        ];
        assert!(publish_classified_tracks(&mut navigation, published, 13));

        assert_eq!(navigation.heard_queue, vec![1]);
        assert_eq!(navigation.unheard_queue, vec![2]);
        assert_eq!(navigation.selected_id, Some(2));
        assert_eq!(ready_selection_track_id(&navigation), Some(2));
        assert_eq!(navigation.restore_did_reset, Some(false));
    }

    #[test]
    fn startup_applies_pending_seek_back_from_first_candidate_and_reports_reset() {
        let mut navigation = NavigationState {
            selected_id: Some(999),
            pending_seek_back: 2,
            unheard_queue: vec![20, 21],
            heard_queue: vec![10, 11, 12],
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        assert!(synchronize_navigation(&mut navigation, false));

        assert_eq!(navigation.phase, DiscoveryPhase::Ready);
        assert_eq!(navigation.selected_id, Some(11));
        assert_eq!(navigation_track_id(&navigation), Some(11));
        assert_eq!(navigation.pending_seek_back, 0);
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn empty_loading_navigation_keeps_saved_identity_until_first_item_arrives() {
        let mut navigation = NavigationState {
            selected_id: Some(42),
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        assert!(!synchronize_navigation(&mut navigation, false));
        assert_eq!(navigation.selected_id, Some(42));
        assert!(!navigation.cursor.is_valid());
        assert_eq!(ready_selection_track_id(&navigation), None);

        navigation.unheard_queue.push(42);
        assert!(synchronize_navigation(&mut navigation, false));
        assert_eq!(navigation.phase, DiscoveryPhase::Ready);
        assert_eq!(ready_selection_track_id(&navigation), Some(42));
    }

    #[test]
    fn empty_navigation_has_no_valid_cursor() {
        let mut navigation = NavigationState {
            selected_id: Some(42),
            cursor: NavigationCursor::from(7),
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        finish_navigation(&mut navigation, true);
        assert_eq!(navigation.phase, DiscoveryPhase::Exhausted);
        assert!(!navigation.cursor.is_valid());
        assert_eq!(navigation.selected_id, Some(42));
        assert_eq!(navigation_track_id(&navigation), None);
        assert_eq!(navigation.cursor.next(0, 0), None);
        assert_eq!(navigation.cursor.prev(0, 0), None);
    }

    #[test]
    fn minimum_persisted_cursor_is_safe_empty_state() {
        let cursor = NavigationCursor::from(isize::MIN);
        assert!(!cursor.is_valid());
        assert_eq!(isize::from(cursor), isize::MIN);
    }

    #[test]
    fn cursor_stops_at_queue_boundaries() {
        let unheard = NavigationCursor::new(ListKind::Unheard, 0, 1).unwrap();
        let heard = NavigationCursor::new(ListKind::Heard, 0, 1).unwrap();

        assert_eq!(unheard.next(1, 0), None);
        assert_eq!(unheard.prev(1, 0), None);
        assert_eq!(heard.next(0, 1), None);
        assert_eq!(heard.prev(0, 1), None);
        assert_eq!(unheard.prev(1, 1).map(|c| c.list()), Some(ListKind::Heard));
        assert_eq!(heard.next(1, 1).map(|c| c.list()), Some(ListKind::Unheard));
    }

    #[test]
    fn cursor_normalization_selects_first_unheard_instead_of_saved_identity() {
        let mut navigation = NavigationState {
            selected_id: Some(99),
            unheard_queue: vec![1, 2],
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };
        assert!(synchronize_navigation(&mut navigation, false));
        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.unheard_queue, vec![1, 2]);
        assert_eq!(navigation.heard_queue, Vec::<u32>::new());
    }

    #[test]
    fn first_unheard_selection_replaces_saved_heard_track() {
        let mut navigation = NavigationState {
            selected_id: Some(2),
            unheard_queue: vec![1, 3],
            heard_queue: vec![2, 4],
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        assert!(synchronize_navigation(&mut navigation, false));
        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.cursor.list(), ListKind::Unheard);
        assert_eq!(navigation.cursor.index(), 0);
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn first_unheard_selection_resets_when_saved_id_is_later() {
        let mut navigation = NavigationState {
            selected_id: Some(3),
            unheard_queue: vec![1, 3],
            heard_queue: vec![2, 4],
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        assert!(synchronize_navigation(&mut navigation, false));
        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.cursor.list(), ListKind::Unheard);
        assert_eq!(navigation.cursor.index(), 0);
        assert_eq!(navigation.restore_did_reset, Some(true));
    }

    #[test]
    fn heard_only_terminal_state_keeps_saved_identity_but_has_no_selection() {
        let mut navigation = NavigationState {
            selected_id: Some(2),
            heard_queue: vec![2, 4],
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        finish_navigation(&mut navigation, true);
        assert_eq!(navigation.phase, DiscoveryPhase::Exhausted);
        assert_eq!(navigation.selected_id, Some(2));
        assert!(!navigation.cursor.is_valid());
        assert_eq!(navigation_track_id(&navigation), None);
        assert_eq!(ready_selection_track_id(&navigation), None);
    }

    #[test]
    fn previous_unmarks_departing_and_arriving_heard_tracks_and_restores_identity() {
        let mut navigation = NavigationState {
            selected_id: Some(2),
            cursor: NavigationCursor::new(ListKind::Heard, 1, 2).unwrap(),
            unheard_queue: vec![3],
            heard_queue: vec![1, 2],
            phase: DiscoveryPhase::Ready,
            ..NavigationState::default()
        };
        let mut cache = TrackCache {
            track_ids: [1, 2, 4].into_iter().collect(),
            album_ids: [10].into_iter().collect(),
            selected_id: Some(2),
            cursor: -2,
            ..TrackCache::default()
        };
        let album_listens = DashMap::new();
        album_listens.insert(10, [1, 2].into_iter().collect::<AlbumListens>());
        let album_valid_tracks = DashMap::new();
        album_valid_tracks.insert(10, [1, 2].into_iter().collect::<HashSet<_>>());
        let original_unheard_queue = navigation.unheard_queue.clone();
        let original_heard_queue = navigation.heard_queue.clone();
        let (cursor, departing_id, arriving_id) = previous_ids(&navigation).unwrap();
        assert_eq!(
            cursor,
            NavigationCursor::new(ListKind::Heard, 0, 2).unwrap()
        );
        assert_eq!(departing_id, 2);
        assert_eq!(arriving_id, 1);
        assert!(select_previous_without_reordering(
            &mut navigation,
            departing_id,
            arriving_id
        ));
        unmark_listened_tracks(
            &[(2, 10), (1, 10)],
            &album_listens,
            &album_valid_tracks,
            &mut cache,
        );

        assert_eq!(navigation.selected_id, Some(1));
        assert_eq!(navigation.cursor.list(), ListKind::Heard);
        assert_eq!(navigation.cursor.index(), 0);
        assert_eq!(navigation.unheard_queue, original_unheard_queue);
        assert_eq!(navigation.heard_queue, original_heard_queue);
        assert_eq!(navigation_track_id(&navigation), Some(1));
        assert!(cache.track_ids.is_disjoint(&[1, 2].into_iter().collect()));
        assert!(!cache.album_ids.contains(&10));
        assert!(!listened_album_is_complete(
            &album_valid_tracks.get(&10).unwrap(),
            &album_listens.get(&10).unwrap()
        ));
        assert!(queue_ids_are_unique(&navigation));

        let directory = tempdir().unwrap();
        let cache_path = directory.path().join("discovery_cache.bin");
        cache.__place_localsavefile_above_any_derives.path = Some(cache_path.clone());
        update_navigation_cache(&mut cache, navigation.selected_id, navigation.cursor.into());
        assert!(save_track_cache(&mut cache, true));
        let mut persisted = TrackCache::default();
        persisted.load_file(cache_path.to_str().unwrap()).unwrap();
        assert_eq!(persisted.selected_id, Some(1));
        assert_eq!(persisted.cursor, -1);
        assert!(persisted
            .track_ids
            .is_disjoint(&[1, 2].into_iter().collect()));
        assert!(persisted.track_ids.contains(&4));

        let discovery_order = [1, 2, 3, 4, 5, 6];
        let mut restored = NavigationState {
            selected_id: persisted.selected_id,
            cursor: NavigationCursor::from(persisted.cursor),
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };
        for track_id in discovery_order {
            if track_is_heard(track_id, &persisted) {
                restored.heard_queue.push(track_id);
            } else {
                restored.unheard_queue.push(track_id);
            }
        }
        assert!(synchronize_navigation(&mut restored, false));
        assert_eq!(restored.selected_id, Some(1));
        assert_eq!(restored.unheard_queue, vec![1, 2, 3, 5, 6]);
        assert_eq!(restored.heard_queue, vec![4]);
        assert_eq!(restored.cursor.list(), ListKind::Unheard);
        assert_eq!(restored.cursor.index(), 0);
        assert_eq!(restored.restore_did_reset, Some(false));
    }

    #[test]
    fn previous_repeatedly_changes_selection_without_reordering_live_queues() {
        let mut navigation = NavigationState {
            selected_id: Some(3),
            cursor: NavigationCursor::new(ListKind::Heard, 2, 4).unwrap(),
            unheard_queue: vec![5, 6],
            heard_queue: vec![1, 2, 3, 4],
            phase: DiscoveryPhase::Ready,
            ..NavigationState::default()
        };
        let unheard_before = navigation.unheard_queue.clone();
        let heard_before = navigation.heard_queue.clone();

        for expected in [2, 1] {
            let (_, departing_id, arriving_id) = previous_ids(&navigation).unwrap();
            assert!(select_previous_without_reordering(
                &mut navigation,
                departing_id,
                arriving_id
            ));
            assert_eq!(navigation_track_id(&navigation), Some(expected));
            assert_eq!(navigation.unheard_queue, unheard_before);
            assert_eq!(navigation.heard_queue, heard_before);
        }

        for expected in [2, 3] {
            let next = navigation
                .cursor
                .next(navigation.unheard_queue.len(), navigation.heard_queue.len())
                .unwrap();
            navigation.cursor = next;
            navigation.selected_id = navigation_track_id(&navigation);
            assert_eq!(navigation_track_id(&navigation), Some(expected));
            assert_eq!(navigation.unheard_queue, unheard_before);
            assert_eq!(navigation.heard_queue, heard_before);
        }
    }

    #[test]
    fn previous_at_first_unheard_leaves_classification_and_selection_unchanged() {
        let navigation = NavigationState {
            selected_id: Some(1),
            cursor: NavigationCursor::new(ListKind::Unheard, 0, 2).unwrap(),
            unheard_queue: vec![1, 2],
            heard_queue: Vec::new(),
            phase: DiscoveryPhase::Ready,
            ..NavigationState::default()
        };
        let before = navigation.clone();
        assert_eq!(previous_ids(&navigation), None);
        assert_eq!(navigation.selected_id, before.selected_id);
        assert_eq!(navigation.cursor, before.cursor);
        assert_eq!(navigation.unheard_queue, before.unheard_queue);
        assert_eq!(navigation.heard_queue, before.heard_queue);
    }

    #[test]
    fn previous_unmarking_clears_album_cache_when_any_track_is_unmarked() {
        let album_listens = DashMap::new();
        album_listens.insert(10, [1, 2, 3].into_iter().collect::<AlbumListens>());
        let album_valid_tracks = DashMap::new();
        album_valid_tracks.insert(10, [1, 2, 3].into_iter().collect::<HashSet<_>>());
        let mut cache = TrackCache {
            track_ids: [1, 2, 3].into_iter().collect(),
            album_ids: [10].into_iter().collect(),
            ..TrackCache::default()
        };

        unmark_listened_tracks(&[(1, 10)], &album_listens, &album_valid_tracks, &mut cache);

        assert_eq!(cache.track_ids, [2, 3].into_iter().collect());
        assert!(!cache.album_ids.contains(&10));
        assert!(!listened_album_is_complete(
            &album_valid_tracks.get(&10).unwrap(),
            &album_listens.get(&10).unwrap()
        ));
    }

    fn queue_ids_are_unique(navigation: &NavigationState) -> bool {
        let mut ids = HashSet::new();
        navigation
            .unheard_queue
            .iter()
            .chain(&navigation.heard_queue)
            .all(|track_id| ids.insert(*track_id))
    }

    #[test]
    fn loading_capacity_ignores_persisted_cursor_until_identity_restore() {
        let navigation = NavigationState {
            cursor: NavigationCursor::from(99),
            unheard_queue: vec![1, 2],
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };
        assert_eq!(safe_unheard_start(&navigation), 0);
    }

    #[test]
    fn startup_selection_uses_published_identity_and_passes_it_through() {
        let run = DiscoveryRun::new(7, Arc::new(BandcampProvider));
        let selected_id = 41;
        run.entry_cache.insert(
            selected_id,
            Entry {
                name: Arc::from("selected track"),
                artist: Arc::from("artist"),
                album_name: Arc::from("album"),
                album_art_url: None,
                url: Arc::from("https://example.test/selected-track"),
                genre: None,
                secondary_tag: None,
            },
        );
        let mut loading = loading_navigation(Some(42));
        assert!(publish_classified_tracks(
            &mut loading,
            [(41, false), (42, false)],
            7
        ));
        let ready_id = ready_selection_track_id(&loading).unwrap();

        assert_eq!(ready_id, selected_id);
        assert_eq!(
            selection_from_run(&run, ready_id).unwrap().track_id,
            selected_id
        );
    }

    #[test]
    fn exhausted_selection_is_available_only_when_a_track_exists() {
        let available = NavigationState {
            selected_id: Some(42),
            cursor: NavigationCursor::new(ListKind::Unheard, 0, 1).unwrap(),
            unheard_queue: vec![42],
            phase: DiscoveryPhase::Exhausted,
            ..NavigationState::default()
        };
        assert_eq!(ready_selection_track_id(&available), Some(42));
        assert_eq!(available.phase, DiscoveryPhase::Exhausted);

        let empty = NavigationState {
            selected_id: Some(42),
            phase: DiscoveryPhase::Exhausted,
            ..NavigationState::default()
        };
        assert_eq!(ready_selection_track_id(&empty), None);
        assert_eq!(empty.phase, DiscoveryPhase::Exhausted);

        let pending = NavigationState {
            pending_next: true,
            ..available.clone()
        };
        assert_eq!(ready_selection_track_id(&pending), None);
    }

    #[test]
    fn seek_back_accepts_exhausted_navigation_with_a_selection() {
        let mut navigation = NavigationState {
            selected_id: Some(42),
            cursor: NavigationCursor::new(ListKind::Unheard, 1, 2).unwrap(),
            unheard_queue: vec![41, 42],
            phase: DiscoveryPhase::Exhausted,
            ..NavigationState::default()
        };

        assert_eq!(
            seek_back_navigation(&mut navigation, 1),
            SeekBackOutcome::Applied
        );

        assert_eq!(navigation.phase, DiscoveryPhase::Exhausted);
        assert_eq!(navigation.selected_id, Some(41));
        assert_eq!(navigation_track_id(&navigation), Some(41));
    }

    #[test]
    fn seek_back_without_exhausted_selection_preserves_cached_identity() {
        let mut navigation = NavigationState {
            selected_id: Some(42),
            phase: DiscoveryPhase::Exhausted,
            ..NavigationState::default()
        };
        let before = navigation.clone();

        assert_eq!(
            seek_back_navigation(&mut navigation, 2),
            SeekBackOutcome::Ignored
        );

        assert_eq!(navigation.pending_seek_back, 0);
        assert_eq!(navigation.selected_id, Some(42));
        assert!(!navigation.cursor.is_valid());
        assert_eq!(navigation, before);
    }

    #[test]
    fn capacity_snapshot_is_owned_before_heard_classification() {
        let navigation = NavigationState {
            cursor: NavigationCursor::from(1),
            unheard_queue: vec![10, 11, 12],
            phase: DiscoveryPhase::Ready,
            ..NavigationState::default()
        };
        let snapshot = snapshot_unheard_for_capacity(&navigation);
        assert_eq!(snapshot, vec![11, 12]);
    }

    #[test]
    fn pending_next_is_cleared_by_reset_and_previous() {
        let mut navigation = NavigationState {
            pending_next: true,
            pending_next_generation: Some(4),
            pending_next_expected: Some(7),
            ..NavigationState::default()
        };
        reset_pending_next(&mut navigation);
        assert!(!navigation.pending_next);
        assert_eq!(navigation.pending_next_generation, None);
        assert_eq!(navigation.pending_next_expected, None);
    }

    #[test]
    fn pending_next_after_empty_startup_keeps_first_published_track() {
        let generation = 7;
        let mut navigation = loading_navigation(None);
        navigation.current_generation = generation;
        queue_pending_next(&mut navigation);
        let mut pending = PendingAlbumTracks {
            album_id: 1,
            track_ids: vec![42, 43],
            next: 0,
        };
        let publication = collect_pending_album_tracks(&pending, 0, 32, |_| false).unwrap();

        let (finished, synchronized) =
            publish_pending_album_tracks(&mut navigation, &mut pending, publication, generation);

        assert!(finished);
        assert!(synchronized);
        assert_eq!(navigation.selected_id, Some(42));
        assert_eq!(ready_selection_track_id(&navigation), Some(42));
        assert_eq!(navigation.unheard_queue, vec![42, 43]);
        assert!(!navigation.pending_next);
    }

    #[test]
    fn pending_next_helper_clears_invalid_pending_state() {
        let mut navigation = NavigationState {
            pending_next: true,
            pending_next_generation: Some(7),
            pending_next_expected: None,
            current_generation: 7,
            phase: DiscoveryPhase::Loading,
            ..NavigationState::default()
        };

        navigation.unheard_queue.push(42);
        assert!(synchronize_navigation(&mut navigation, false));
        let _ = apply_pending_next(&mut navigation, 7);

        assert_eq!(navigation.selected_id, Some(42));
        assert_eq!(navigation_track_id(&navigation), Some(42));
        assert!(!navigation.pending_next);
    }

    #[test]
    fn only_normal_url_exhaustion_allows_exhausted_phase() {
        assert_ne!(
            DiscoveryPhase::Error("provider failure".into()),
            DiscoveryPhase::Exhausted
        );
    }

    #[test]
    fn navigation_window_is_bounded_and_keeps_cursor_context() {
        let queue: Vec<TrackID> = (0..100).collect();
        let cursor = NavigationCursor {
            list: ListKind::Heard,
            index: 50,
            valid: true,
        };

        let (start, window) = navigation_window(&queue, cursor, ListKind::Heard, 5);

        assert_eq!(window, vec![48, 49, 50, 51, 52]);
        assert_eq!(start, 48);
    }

    #[test]
    fn navigation_window_clamps_at_queue_edges() {
        let queue: Vec<TrackID> = (0..4).collect();
        let cursor = NavigationCursor {
            list: ListKind::Heard,
            index: 0,
            valid: true,
        };

        let (start, window) = navigation_window(&queue, cursor, ListKind::Heard, 3);

        assert_eq!(start, 0);
        assert_eq!(window, vec![0, 1, 2]);
    }

    #[test]
    fn save_due_coalesces_until_interval() {
        let now = std::time::Instant::now();
        assert!(save_due(None, now));
        assert!(!save_due(
            Some(now),
            now + DISCOVERY_SAVE_INTERVAL - Duration::from_millis(1)
        ));
        assert!(save_due(Some(now), now + DISCOVERY_SAVE_INTERVAL));
    }

    fn lookahead_test_entry(name: &str, album_name: &str, url: &str) -> Entry {
        Entry {
            name: Arc::from(name),
            artist: Arc::from("Artist"),
            album_name: Arc::from(album_name),
            album_art_url: None,
            url: Arc::from(url),
            ..Entry::default()
        }
    }

    #[test]
    fn lookahead_collision_preserves_first_track_location_mapping() {
        let locations = DashMap::new();
        assert!(insert_track_location_if_vacant(&locations, 10, 100));
        assert!(!insert_track_location_if_vacant(&locations, 10, 200));
        assert_eq!(*locations.get(&10).unwrap(), 100);
    }

    #[test]
    fn lookahead_lookup_returns_exact_same_album_successor_and_generation() {
        let generation = 7;
        let run = DiscoveryRun::new(generation, Arc::new(BandcampProvider));
        let e1 = lookahead_test_entry("Track 1", "Album A", "https://example.test/1");
        let e2 = lookahead_test_entry("Track 2", "Album A", "https://example.test/2");
        let e3 = lookahead_test_entry("Track 3", "Album B", "https://example.test/3");
        run.track_locations.insert(1, 10);
        run.track_locations.insert(2, 10);
        run.track_locations.insert(3, 20);
        run.entry_cache.insert(1, e1.clone());
        run.entry_cache.insert(2, e2.clone());
        run.entry_cache.insert(3, e3.clone());

        let nav_unheard = NavigationState {
            selected_id: Some(1),
            cursor: NavigationCursor::new(ListKind::Unheard, 0, 3).unwrap(),
            unheard_queue: vec![1, 2, 3],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };
        assert_eq!(
            same_album_next_selection_in(&nav_unheard, &run, generation, 1, &e1),
            Some((
                generation,
                TrackSelection {
                    track_id: 2,
                    entry: e2.clone(),
                }
            ))
        );

        let nav_heard_to_unheard = NavigationState {
            selected_id: Some(1),
            cursor: NavigationCursor::new(ListKind::Heard, 0, 1).unwrap(),
            heard_queue: vec![1],
            unheard_queue: vec![2, 3],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };
        assert_eq!(
            same_album_next_selection_in(&nav_heard_to_unheard, &run, generation, 1, &e1),
            Some((
                generation,
                TrackSelection {
                    track_id: 2,
                    entry: e2.clone(),
                }
            ))
        );

        let nav_cross_album = NavigationState {
            selected_id: Some(2),
            cursor: NavigationCursor::new(ListKind::Unheard, 1, 3).unwrap(),
            unheard_queue: vec![1, 2, 3],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };
        assert_eq!(
            same_album_next_selection_in(&nav_cross_album, &run, generation, 2, &e2),
            None
        );
    }

    #[test]
    fn lookahead_lookup_rejects_identical_display_names_across_different_ids() {
        let generation = 9;
        let run = DiscoveryRun::new(generation, Arc::new(BandcampProvider));
        let same_display_1 =
            lookahead_test_entry("Intro", "Shared Name", "https://example.test/a1");
        let same_display_2 =
            lookahead_test_entry("Intro", "Shared Name", "https://example.test/a2");
        run.track_locations.insert(101, 1);
        run.track_locations.insert(202, 2);
        run.entry_cache.insert(101, same_display_1.clone());
        run.entry_cache.insert(202, same_display_2.clone());

        let nav = NavigationState {
            selected_id: Some(101),
            cursor: NavigationCursor::new(ListKind::Unheard, 0, 2).unwrap(),
            unheard_queue: vec![101, 202],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };
        // Different canonical album IDs despite identical display album_name.
        assert_eq!(
            same_album_next_selection_in(&nav, &run, generation, 101, &same_display_1),
            None
        );
        // Mismatched current TrackID even if display names match.
        run.track_locations.insert(202, 1);
        assert_eq!(
            same_album_next_selection_in(&nav, &run, generation, 202, &same_display_1),
            None
        );
        // Duplicate TrackID in queue must be rejected.
        let dup_nav = NavigationState {
            selected_id: Some(101),
            cursor: NavigationCursor::new(ListKind::Unheard, 0, 2).unwrap(),
            unheard_queue: vec![101, 101],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };
        assert_eq!(
            same_album_next_selection_in(&dup_nav, &run, generation, 101, &same_display_1),
            None
        );
    }

    #[test]
    fn lookahead_lookup_rejects_mismatched_current_track_and_generation_or_no_successor() {
        let generation = 11;
        let run = DiscoveryRun::new(generation, Arc::new(BandcampProvider));
        let e1 = lookahead_test_entry("Track 1", "Album A", "https://example.test/1");
        let e2 = lookahead_test_entry("Track 2", "Album A", "https://example.test/2");
        run.track_locations.insert(1, 10);
        run.track_locations.insert(2, 10);
        run.entry_cache.insert(1, e1.clone());
        run.entry_cache.insert(2, e2.clone());

        let nav = NavigationState {
            selected_id: Some(1),
            cursor: NavigationCursor::new(ListKind::Unheard, 0, 2).unwrap(),
            unheard_queue: vec![1, 2],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };

        // Mismatched current entry.
        assert_eq!(
            same_album_next_selection_in(&nav, &run, generation, 1, &e2),
            None
        );
        // Generation mismatch.
        assert_eq!(
            same_album_next_selection_in(&nav, &run, generation + 1, 1, &e1),
            None
        );
        // pending_next blocks lookahead.
        let pending_nav = NavigationState {
            pending_next: true,
            ..nav.clone()
        };
        assert_eq!(
            same_album_next_selection_in(&pending_nav, &run, generation, 1, &e1),
            None
        );
        // No successor at end of queue.
        let last_nav = NavigationState {
            selected_id: Some(2),
            cursor: NavigationCursor::new(ListKind::Unheard, 1, 2).unwrap(),
            unheard_queue: vec![1, 2],
            phase: DiscoveryPhase::Ready,
            current_generation: generation,
            ..NavigationState::default()
        };
        assert_eq!(
            same_album_next_selection_in(&last_nav, &run, generation, 2, &e2),
            None
        );
        // Stopped run rejects lookahead.
        run.stop_workers.store(true, Relaxed);
        assert_eq!(
            same_album_next_selection_in(&nav, &run, generation, 1, &e1),
            None
        );
    }

    #[test]
    fn album_metadata_tags_maps_aliases_and_categories_case_insensitively() {
        let hip_hop = album_metadata_tags(Some("HIP-HOP-RAP"));
        assert_eq!(hip_hop.genre.as_deref(), Some("Hip-hop/Rap"));
        assert_eq!(hip_hop.secondary_tag, None);

        let hip_hop_slash = album_metadata_tags(Some("Hip-Hop/Rap, boom bap"));
        assert_eq!(hip_hop_slash.genre.as_deref(), Some("Hip-hop/Rap"));
        assert_eq!(hip_hop_slash.secondary_tag.as_deref(), Some("boom bap"));

        let rnb = album_metadata_tags(Some("r-b-soul"));
        assert_eq!(rnb.genre.as_deref(), Some("R&B/Soul"));
        assert_eq!(rnb.secondary_tag, None);

        let rnb_slash = album_metadata_tags(Some("R&B/Soul, neo-soul"));
        assert_eq!(rnb_slash.genre.as_deref(), Some("R&B/Soul"));
        assert_eq!(rnb_slash.secondary_tag.as_deref(), Some("neo-soul"));

        let spoken_dash = album_metadata_tags(Some("SPOKEN-WORD"));
        assert_eq!(spoken_dash.genre.as_deref(), Some("Spoken word"));
        assert_eq!(spoken_dash.secondary_tag, None);

        let spoken_space = album_metadata_tags(Some("Spoken Word, poetry"));
        assert_eq!(spoken_space.genre.as_deref(), Some("Spoken word"));
        assert_eq!(spoken_space.secondary_tag.as_deref(), Some("poetry"));

        let ordinary = album_metadata_tags(Some("eLeCtRoNiC, synthwave"));
        assert_eq!(ordinary.genre.as_deref(), Some("Electronic"));
        assert_eq!(ordinary.secondary_tag.as_deref(), Some("synthwave"));
    }

    #[test]
    fn album_metadata_tags_rejects_all_and_substring_inference() {
        let only_all = album_metadata_tags(Some("all"));
        assert_eq!(only_all.genre, None);
        assert_eq!(only_all.secondary_tag, None);

        let all_then_tag = album_metadata_tags(Some("ALL, post-rock, nu-jazz"));
        assert_eq!(all_then_tag.genre, None);
        assert_eq!(all_then_tag.secondary_tag.as_deref(), Some("post-rock"));

        let all_then_genre = album_metadata_tags(Some("all, Ambient"));
        assert_eq!(all_then_genre.genre.as_deref(), Some("Ambient"));
        assert_eq!(all_then_genre.secondary_tag, None);
    }

    #[test]
    fn album_metadata_tags_selects_first_genre_and_excludes_same_genre_aliases() {
        let multiple_genres = album_metadata_tags(Some("ambient, electronic, idm"));
        assert_eq!(multiple_genres.genre.as_deref(), Some("Ambient"));
        assert_eq!(multiple_genres.secondary_tag.as_deref(), Some("electronic"));

        let genre_after_tag = album_metadata_tags(Some("synthwave, electronic, ambient"));
        assert_eq!(genre_after_tag.genre.as_deref(), Some("Electronic"));
        assert_eq!(genre_after_tag.secondary_tag.as_deref(), Some("synthwave"));

        let duplicate_alias_only = album_metadata_tags(Some("hip-hop/rap, HIP-HOP-RAP"));
        assert_eq!(duplicate_alias_only.genre.as_deref(), Some("Hip-hop/Rap"));
        assert_eq!(duplicate_alias_only.secondary_tag, None);

        let duplicate_alias_then_other = album_metadata_tags(Some("r&b/soul, r-b-soul, neo-soul"));
        assert_eq!(
            duplicate_alias_then_other.genre.as_deref(),
            Some("R&B/Soul")
        );
        assert_eq!(
            duplicate_alias_then_other.secondary_tag.as_deref(),
            Some("neo-soul")
        );
    }

    #[test]
    fn album_metadata_tags_handles_missing_empty_and_control_char_tags() {
        assert_eq!(album_metadata_tags(None), AlbumMetadataTags::default());
        assert_eq!(album_metadata_tags(Some("")), AlbumMetadataTags::default());
        assert_eq!(
            album_metadata_tags(Some(" ,  , \t ")),
            AlbumMetadataTags::default()
        );

        let dirty = album_metadata_tags(Some(
            "\x1b[31mnoise, \x07, synth\x00wave, foo\nbar, jazz, bebop",
        ));
        assert_eq!(dirty.genre.as_deref(), Some("Jazz"));
        assert_eq!(dirty.secondary_tag.as_deref(), Some("bebop"));

        let all_dirty = album_metadata_tags(Some("\x1b[31mrock, bad\x07tag"));
        assert_eq!(all_dirty, AlbumMetadataTags::default());
    }

    #[test]
    fn entry_from_run_fallback_populates_genre_and_secondary_tag_from_album() {
        let run = DiscoveryRun::new(11, Arc::new(BandcampProvider));
        let track_id = 101;
        let album_id = 202;
        let mut tracks = std::collections::BTreeMap::new();
        tracks.insert(
            track_id,
            Track {
                id: track_id,
                num: 1,
                name: Arc::from("Track One"),
                url: Arc::from("https://example.test/track-one"),
                album_id,
            },
        );
        run.album_map.insert(
            album_id,
            Album {
                id: album_id,
                artist: Arc::from("Artist"),
                name: Arc::from("Album"),
                tracks,
                tags: Some(Arc::from("synthwave, Electronic, idm")),
                album_art_url: Some(Arc::from("https://example.test/art.jpg")),
                ..Album::default()
            },
        );
        run.track_locations.insert(track_id, album_id);

        let entry = entry_from_run(&run, track_id).expect("fallback entry");
        assert_eq!(entry.name.as_ref(), "Track One");
        assert_eq!(entry.genre.as_deref(), Some("Electronic"));
        assert_eq!(entry.secondary_tag.as_deref(), Some("synthwave"));
    }

    #[test]
    fn duplicate_album_admission_preserves_existing_album_and_listens() {
        let gen = GENERATION.load(Relaxed);
        let run = DiscoveryRun::new(gen, Arc::new(BandcampProvider));
        let album_id = 9_910_001;
        ALBUM_LISTENS.remove(&album_id);

        let album = |title: &str| Album {
            id: album_id,
            artist: Arc::from("Artist"),
            name: Arc::from(title),
            ..Album::default()
        };

        assert!(admit_album(&run, gen, album_id, album("First")));
        ALBUM_LISTENS.get_mut(&album_id).unwrap().insert(77);
        assert!(!admit_album(&run, gen, album_id, album("Duplicate")));
        assert_eq!(run.album_map.get(&album_id).unwrap().name.as_ref(), "First");
        assert!(ALBUM_LISTENS.get(&album_id).unwrap().contains(&77));
        ALBUM_LISTENS.remove(&album_id);
    }

    #[tokio::test]
    async fn page_zero_retries_transient_error_before_succeeding() {
        use crate::bandmix::provider::BoxFuture;

        struct FlakyFirstPageProvider {
            attempts: AtomicU32,
        }

        impl DiscoveryProvider for FlakyFirstPageProvider {
            fn fetch_album_urls<'a>(
                &'a self,
                _function: &'a Function,
            ) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
                Box::pin(async move {
                    let n = self.attempts.fetch_add(1, SeqCst);
                    if n == 0 {
                        anyhow::bail!("transient page 0 error");
                    }
                    if n == 1 {
                        return Ok(vec!["https://example.test/album/1".to_string()]);
                    }
                    Ok(Vec::new())
                })
            }

            fn fetch_album<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, anyhow::Result<Album>> {
                Box::pin(async move { anyhow::bail!("unused") })
            }
        }

        let gen = GENERATION.fetch_add(1, SeqCst) + 1;
        let provider = Arc::new(FlakyFirstPageProvider {
            attempts: AtomicU32::new(0),
        });
        let run = Arc::new(DiscoveryRun::new(gen, provider.clone()));
        let function = Function::get_web(0, None, None, None, None);
        let mut rx = run.album_url_rx.lock().unwrap().take().unwrap();
        let alb_rx = run.album_rx.lock().unwrap().take().unwrap();
        let alb_tx = run.album_tx.lock().unwrap().take().unwrap();
        run.open_gate();
        discovery_page_urls_job_with_delay(Arc::clone(&run), function, Duration::from_millis(1))
            .await;

        assert!(provider.attempts.load(SeqCst) >= 2);
        assert!(run.url_exhausted.load(Relaxed));
        let received = rx.try_recv().expect("page 0 retry should emit URL");
        assert_eq!(received.data, "https://example.test/album/1");
        drop(alb_tx);
        drop(alb_rx);
    }

    #[tokio::test]
    async fn stop_cancels_inflight_provider_immediately_and_heard_cursor_counts_all_unheard() {
        use crate::bandmix::provider::BoxFuture;

        struct HangingProvider;
        impl DiscoveryProvider for HangingProvider {
            fn fetch_album_urls<'a>(
                &'a self,
                _function: &'a Function,
            ) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    Ok(Vec::new())
                })
            }

            fn fetch_album<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, anyhow::Result<Album>> {
                Box::pin(async move { anyhow::bail!("unused") })
            }
        }

        let nav_on_heard = NavigationState {
            phase: DiscoveryPhase::Ready,
            cursor: NavigationCursor::new(ListKind::Heard, 2, 3).unwrap(),
            heard_queue: vec![10, 11, 12],
            unheard_queue: vec![20, 21, 22],
            ..NavigationState::default()
        };
        assert_eq!(safe_unheard_start(&nav_on_heard), 0);
        assert_eq!(
            snapshot_unheard_for_capacity(&nav_on_heard),
            vec![20, 21, 22]
        );

        let gen = GENERATION.fetch_add(1, SeqCst) + 1;
        let run = Arc::new(DiscoveryRun::new(gen, Arc::new(HangingProvider)));
        run.open_gate();
        let run_for_task = Arc::clone(&run);
        let task = tokio::spawn(async move {
            discovery_page_urls_job_with_delay(
                run_for_task,
                Function::get_web(0, None, None, None, None),
                Duration::from_millis(1),
            )
            .await;
        });
        tokio::task::yield_now().await;
        run.request_stop();
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("stop_tx must cancel in-flight provider immediately")
            .unwrap();
    }
}
