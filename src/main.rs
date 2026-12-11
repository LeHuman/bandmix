use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::tui::TuiApp;
use bandmix::{
    controls::{get_media_controls, MediaControlsSession},
    discovery::{self, Entry, TrackSelection},
    stream::{Player, PreparedTrack},
};
use clap::Parser;
use playback_diagnostics::{
    ProgressEvent, ProgressWatch, SlowLoopLog, LOOP_GAP_THRESHOLD, STALL_THRESHOLD,
};
use rodio::Player as Sink;
use souvlaki::MediaPlayback;
use souvlaki::{MediaControlEvent, MediaMetadata, SeekDirection};
use tracing::{debug, error, info, trace, warn};

#[derive(Parser, Debug, Default)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Genres to blacklist (comma-separated or multiple flags)
    #[arg(short, long, value_delimiter = ',')]
    blacklist: Vec<String>,

    /// Number of tracks to seek back from the last position
    #[arg(short, long)]
    seek_back: Option<usize>,

    /// HTTP request timeout in seconds for Bandcamp discovery/scraping
    #[arg(long)]
    http_timeout_secs: Option<u64>,

    /// Maximum transient HTTP retries for Bandcamp discovery/scraping
    #[arg(long)]
    http_max_retries: Option<u32>,

    #[cfg(target_os = "windows")]
    /// Register the application identity and create a Start Menu shortcut
    #[arg(long)]
    register_app: bool,
}

mod album_art;
mod audio_manager;
mod bandcamp;
mod bandmix;
mod http_client;
mod log_buffer;
mod logging;
mod persistent_files;
mod playback_diagnostics;
mod reactive;
mod settings;
mod temp;
mod tui;
#[cfg(target_os = "windows")]
mod windows_app;

fn publish_track_update(
    track: Entry,
    last_track: &mut Entry,
    controls_guard: &mut Option<MediaControlsSession>,
    tui_app: &Arc<Mutex<TuiApp>>,
    duration: Option<Duration>,
) {
    if (*last_track != track) || (last_track.album_name != track.album_name) {
        if let Some(ref mut c) = controls_guard {
            if let Err(error) = c.set_metadata(MediaMetadata {
                title: Some(&track.name),
                artist: Some(&track.artist),
                album: Some(&track.album_name),
                cover_url: track.album_art_url.as_deref(),
                duration,
            }) {
                warn!(
                    "Failed to update media metadata for '{}': {:?}",
                    track.name, error
                );
            }
        }
        *last_track = track.clone();
    }
    let mut tui_app_guard = tui_app.lock().unwrap();
    tui_app_guard.update_track(track);
}

fn publish_if_current(
    coordinator: &Mutex<RevisionCoordinator>,
    revision: u64,
    publish: impl FnOnce(),
) -> bool {
    let guard = coordinator.lock().unwrap();
    if guard.accepts(revision) {
        publish();
        drop(guard);
        true
    } else {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackIntent {
    Playing,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntentCommand {
    Play,
    Pause,
    Toggle,
}

struct RevisionCoordinator {
    revision: u64,
    pending_natural: Option<PendingNaturalAdvance>,
}

impl RevisionCoordinator {
    fn new() -> Self {
        Self {
            revision: 0,
            pending_natural: None,
        }
    }

    fn advance(&mut self) -> u64 {
        self.revision = self.revision.checked_add(1).expect("revision exhausted");
        self.revision
    }

    fn current(&self) -> u64 {
        self.revision
    }

    fn accepts(&self, revision: u64) -> bool {
        revision == self.revision
    }

    fn set_natural(&mut self, natural: PendingNaturalAdvance) {
        self.pending_natural = Some(natural);
    }

    fn take_natural(&mut self) -> Option<PendingNaturalAdvance> {
        self.pending_natural.take()
    }

    fn clear_natural(&mut self) {
        self.pending_natural = None;
    }
}

#[derive(Debug, Clone)]
struct PlaybackState {
    intent: PlaybackIntent,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            intent: PlaybackIntent::Playing,
        }
    }
}

impl PlaybackState {
    fn apply_intent(&mut self, command: IntentCommand) -> PlaybackIntent {
        self.intent = match command {
            IntentCommand::Play => PlaybackIntent::Playing,
            IntentCommand::Pause => PlaybackIntent::Paused,
            IntentCommand::Toggle => match self.intent {
                PlaybackIntent::Playing => PlaybackIntent::Paused,
                PlaybackIntent::Paused => PlaybackIntent::Playing,
            },
        };
        self.intent
    }
}

struct PendingPreparation {
    request_id: u64,
    track_id: Option<u32>,
    started_at: Instant,
    slow_reported: bool,
    handle: tokio::task::JoinHandle<anyhow::Result<PreparedTrack>>,
}

impl PendingPreparation {
    fn report_if_slow(&mut self, now: Instant, kind: &'static str) {
        let elapsed = now.duration_since(self.started_at);
        if !self.slow_reported && elapsed >= STALL_THRESHOLD {
            self.slow_reported = true;
            warn!(
                operation = "preparation_pending",
                kind,
                request_revision = self.request_id,
                track_id = ?self.track_id,
                elapsed_ms = elapsed.as_millis() as u64,
                task_finished = self.handle.is_finished(),
                "Track preparation result has not been handled yet"
            );
        }
    }
}

struct PendingOutputMigration {
    candidate: crate::audio_manager::OutputCandidate,
    playback_revision: u64,
    source_id: u64,
    target_tx: Option<tokio::sync::oneshot::Sender<Duration>>,
    events: tokio::sync::mpsc::UnboundedReceiver<OutputMigrationEvent>,
    events_open: bool,
    handle: Option<tokio::task::JoinHandle<anyhow::Result<PreparedTrack>>>,
    suspended: bool,
    cancelled: bool,
}

enum OutputMigrationEvent {
    Ready,
}

enum MigrationWake {
    Event(Option<OutputMigrationEvent>),
    Joined(Result<anyhow::Result<PreparedTrack>, tokio::task::JoinError>),
}

async fn next_migration_wake(migration: &mut PendingOutputMigration) -> MigrationWake {
    let PendingOutputMigration {
        events,
        events_open,
        handle,
        ..
    } = migration;
    tokio::select! {
        biased;
        event = events.recv(), if *events_open => MigrationWake::Event(event),
        result = async {
            if let Some(handle) = handle.as_mut() {
                handle.await
            } else {
                std::future::pending().await
            }
        } => MigrationWake::Joined(result),
    }
}

async fn next_pending_migration_wake(
    pending_output: &mut Option<PendingOutputMigration>,
) -> MigrationWake {
    match pending_output.as_mut() {
        Some(migration) => next_migration_wake(migration).await,
        None => std::future::pending().await,
    }
}

fn migration_wake_enabled(pending_output: &Option<PendingOutputMigration>) -> bool {
    pending_output
        .as_ref()
        .is_some_and(|migration| migration.handle.is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputCandidateAction {
    AdoptWithoutTrack,
    StartMigration,
    Dispatch,
}

fn output_candidate_action(
    has_loaded_track: bool,
    pending_playback: bool,
    queued_control: bool,
    pending_natural: bool,
    has_track_entry: bool,
) -> OutputCandidateAction {
    if pending_playback || queued_control || pending_natural {
        OutputCandidateAction::Dispatch
    } else if !has_loaded_track {
        OutputCandidateAction::AdoptWithoutTrack
    } else if has_track_entry {
        OutputCandidateAction::StartMigration
    } else {
        OutputCandidateAction::Dispatch
    }
}

fn failed_output_attempt_matches(
    failed_attempt: Option<(u64, u64, u64)>,
    source_id: u64,
    playback_revision: u64,
    candidate_generation: u64,
) -> bool {
    failed_attempt == Some((source_id, playback_revision, candidate_generation))
}

fn should_start_output_migration(
    action: OutputCandidateAction,
    failed_attempt: Option<(u64, u64, u64)>,
    source_id: u64,
    playback_revision: u64,
    candidate_generation: u64,
) -> bool {
    action == OutputCandidateAction::StartMigration
        && !failed_output_attempt_matches(
            failed_attempt,
            source_id,
            playback_revision,
            candidate_generation,
        )
}

fn startup_candidate(
    snapshot: &crate::audio_manager::AudioSnapshot,
) -> Option<crate::audio_manager::OutputCandidate> {
    snapshot
        .candidate
        .as_ref()
        .filter(|candidate| candidate.generation == snapshot.request_generation)
        .cloned()
}

fn should_terminate_failed_output(snapshot: &crate::audio_manager::AudioSnapshot) -> bool {
    snapshot.active_generation == 0
        && snapshot.candidate.is_none()
        && matches!(
            snapshot.candidate_status,
            Some(crate::audio_manager::AudioOutputStatus::Failed(_))
        )
}

fn should_cancel_output_migration(
    migration: &PendingOutputMigration,
    current_revision: u64,
    source_id: u64,
    request_generation: u64,
    eof_accepted: bool,
) -> bool {
    migration.playback_revision != current_revision
        || migration.source_id != source_id
        || migration.candidate.generation != request_generation
        || eof_accepted
}

fn begin_output_migration_if_ready(
    pending_output: &mut Option<PendingOutputMigration>,
    candidate: crate::audio_manager::OutputCandidate,
    entry: Entry,
    track_id: Option<u32>,
    revision: u64,
    source_id: u64,
) -> bool {
    if pending_output.is_some() {
        return false;
    }
    *pending_output = Some(spawn_output_migration(
        candidate, entry, track_id, revision, source_id,
    ));
    true
}

fn adopt_output_candidate_without_track(
    manager: &crate::audio_manager::AudioManager,
    player: &mut Player,
    candidate: &crate::audio_manager::OutputCandidate,
    inbox: &ControlInbox,
    volume: u8,
) -> bool {
    let sink = Sink::connect_new(&candidate.mixer);
    sink.pause();
    let volume = volume.min(settings::MASTER_VOLUME_MAX);
    sink.set_volume(settings::master_volume_gain(volume));
    let coordinator = inbox.coordinator.lock().unwrap();
    let state = inbox.state.lock().unwrap();
    if !state.queue.is_empty() || state.seek.is_some() || coordinator.pending_natural.is_some() {
        drop(state);
        drop(coordinator);
        sink.stop();
        return false;
    }
    let intent_playing = state.latest_intent == PlaybackIntent::Playing;
    let mut gate = manager.selection_gate();
    let accepted = gate.accept_candidate(candidate.generation).is_ok();
    let mut sink = Some(sink);
    let replaced = if accepted {
        Some(player.replace_output(
            sink.take().unwrap(),
            candidate.generation,
            candidate.lease.clone(),
            None,
            intent_playing,
            volume,
        ))
    } else {
        None
    };
    let retired = gate.take_retired();
    drop(gate);
    drop(state);
    drop(coordinator);
    drop(replaced);
    drop(retired);
    if !accepted {
        sink.take().unwrap().stop();
    }
    accepted
}

fn adopt_output_candidate_if_ready(
    manager: &crate::audio_manager::AudioManager,
    player: &mut Player,
    candidate: &crate::audio_manager::OutputCandidate,
    inbox: &ControlInbox,
    volume_rx: &mut tokio::sync::watch::Receiver<u8>,
) -> bool {
    let volume = (*volume_rx.borrow_and_update()).min(settings::MASTER_VOLUME_MAX);
    adopt_output_candidate_without_track(manager, player, candidate, inbox, volume)
}

#[cfg(test)]
fn make_test_recovery_candidate(generation: u64) -> crate::audio_manager::OutputCandidate {
    let mut candidate = crate::audio_manager::OutputCandidate::test_candidate();
    candidate.generation = generation;
    candidate
}

#[cfg(test)]
fn test_recovery_snapshot(
    generation: u64,
    candidate: Option<crate::audio_manager::OutputCandidate>,
    candidate_status: crate::audio_manager::AudioOutputStatus,
) -> crate::audio_manager::AudioSnapshot {
    crate::audio_manager::AudioSnapshot {
        revision: generation,
        request_generation: generation,
        active_generation: 0,
        desired_device: Some("Headset".into()),
        status: crate::audio_manager::AudioOutputStatus::Reconfiguring,
        active: None,
        candidate,
        candidate_status: Some(candidate_status),
    }
}

async fn wait_for_startup_candidate(
    output_changes: &mut tokio::sync::watch::Receiver<crate::audio_manager::AudioSnapshot>,
    inbox: &ControlInbox,
    startup_controls: &mut Vec<InboxEvent>,
    logged_failure: &mut Option<u64>,
    exclude_generation: Option<u64>,
    mut poll_genre_filter_request: impl FnMut(),
) -> anyhow::Result<Option<crate::audio_manager::OutputCandidate>> {
    let mut genre_filter_poll = tokio::time::interval(Duration::from_millis(50));
    genre_filter_poll.tick().await;

    loop {
        poll_genre_filter_request();

        let snapshot = output_changes.borrow_and_update().clone();
        if let Some(candidate) = startup_candidate(&snapshot) {
            if Some(candidate.generation) != exclude_generation {
                return Ok(Some(candidate));
            }
        }
        if let Some(crate::audio_manager::AudioOutputStatus::Failed(message)) =
            snapshot.candidate_status.as_ref()
        {
            if *logged_failure != Some(snapshot.request_generation) {
                error!(generation = snapshot.request_generation, desired = ?snapshot.desired_device, error = %message, "Initial audio output unavailable; waiting for selection or retry");
                *logged_failure = Some(snapshot.request_generation);
            }
        }
        tokio::select! {
            biased;
            event = inbox.recv() => {
                if is_startup_exit_event(&event) {
                    let mut queued = std::mem::take(startup_controls);
                    queued.push(event);
                    queued.extend(inbox.take_queued_for_startup_exit());
                    inbox.restore_front(queued);
                    return Ok(None);
                }
                startup_controls.push(event);
            }
            changed = output_changes.changed() => {
                if changed.is_err() {
                    inbox.restore_front(std::mem::take(startup_controls));
                    return Err(anyhow::anyhow!("Audio output manager stopped before startup"));
                }
            }
            _ = genre_filter_poll.tick() => {}
        }
    }
}

fn apply_pending_genre_filter_request(
    tui_app: &Arc<Mutex<TuiApp>>,
    mut apply: impl FnMut(HashSet<String>, crate::settings::GenreFilterMode),
) {
    let request = { tui_app.lock().unwrap().take_genre_filter_request() };
    if let Some((genres, mode)) = request {
        apply(genres, mode);
    }
}

fn spawn_migration_worker<F>(
    work: impl FnOnce(tokio::sync::mpsc::UnboundedSender<OutputMigrationEvent>) -> F + Send + 'static,
) -> (
    tokio::task::JoinHandle<anyhow::Result<PreparedTrack>>,
    tokio::sync::mpsc::UnboundedReceiver<OutputMigrationEvent>,
)
where
    F: std::future::Future<Output = anyhow::Result<PreparedTrack>> + Send + 'static,
{
    let (event_tx, events) = tokio::sync::mpsc::unbounded_channel();
    let handle = tokio::spawn(async move { work(event_tx).await });
    (handle, events)
}

fn accept_initial_candidate(inbox: &ControlInbox, accept: impl FnOnce() -> bool) -> bool {
    let _coordinator = inbox.coordinator.lock().unwrap();
    let state = inbox.state.lock().unwrap();
    let terminal_queued = state.queue.iter().any(|queued| {
        matches!(
            queued,
            QueuedControl::User {
                event: MediaControlEvent::Stop | MediaControlEvent::Quit,
                ..
            }
        )
    });
    !terminal_queued && accept()
}

#[allow(clippy::too_many_arguments)]
fn apply_playback_intent_event(
    event: MediaControlEvent,
    revision: u64,
    inbox: &ControlInbox,
    playback_state: &mut PlaybackState,
    player: &mut Player,
    pending_output: &mut Option<PendingOutputMigration>,
    deferred_seek: &mut Option<DeferredSeek>,
    pending_load: &mut Option<PendingPreparation>,
    pending_seek: &mut Option<PendingPreparation>,
    pending_seek_source_id: &mut Option<u64>,
) -> bool {
    match event {
        MediaControlEvent::Play => {
            playback_state.apply_intent(IntentCommand::Play);
            return dispatch_loaded_play(revision, inbox, player, pending_output);
        }
        MediaControlEvent::Pause => {
            playback_state.apply_intent(IntentCommand::Pause);
            let accepts_revision = {
                let coordinator = inbox.coordinator.lock().unwrap();
                coordinator.accepts(revision)
            };
            if accepts_revision {
                *deferred_seek = None;
                if let Some(preparation) = pending_load.take() {
                    abort_preparation(preparation, "load");
                }
                if let Some(preparation) = pending_seek.take() {
                    abort_preparation(preparation, "hard seek");
                }
                *pending_seek_source_id = None;
                player.pause();
                if let Some(migration) = pending_output.as_mut() {
                    cancel_output_migration(migration, player, inbox);
                }
            }
        }
        MediaControlEvent::Toggle => {
            let next_intent = playback_state.apply_intent(IntentCommand::Toggle);
            let accepts_revision = {
                let coordinator = inbox.coordinator.lock().unwrap();
                coordinator.accepts(revision)
            };
            if !accepts_revision {
                return false;
            }
            if next_intent == PlaybackIntent::Paused {
                *deferred_seek = None;
                if let Some(preparation) = pending_load.take() {
                    abort_preparation(preparation, "load");
                }
                if let Some(preparation) = pending_seek.take() {
                    abort_preparation(preparation, "hard seek");
                }
                *pending_seek_source_id = None;
                player.pause();
                if let Some(migration) = pending_output.as_mut() {
                    cancel_output_migration(migration, player, inbox);
                }
            } else if player.output_migration_suspended() {
                if let Some(migration) = pending_output.as_mut() {
                    cancel_output_migration(migration, player, inbox);
                }
            } else {
                player.play();
            }
        }
        _ => return false,
    }
    true
}

fn dispatch_loaded_play(
    revision: u64,
    inbox: &ControlInbox,
    player: &mut Player,
    pending_output: &mut Option<PendingOutputMigration>,
) -> bool {
    dispatch_loaded_play_with_hook(revision, inbox, player, pending_output, || {})
}

fn dispatch_loaded_play_with_hook(
    revision: u64,
    inbox: &ControlInbox,
    player: &mut Player,
    pending_output: &mut Option<PendingOutputMigration>,
    after_revision_check: impl FnOnce(),
) -> bool {
    let allowed = {
        let coordinator = inbox.coordinator.lock().unwrap();
        play_retry_allowed(&coordinator, revision)
    };
    after_revision_check();
    if !allowed {
        return false;
    }
    if player.output_migration_suspended() {
        if let Some(migration) = pending_output.as_mut() {
            cancel_output_migration(migration, player, inbox);
        }
    } else {
        player.play();
    }
    true
}

fn spawn_output_migration(
    candidate: crate::audio_manager::OutputCandidate,
    entry: Entry,
    track_id: Option<u32>,
    playback_revision: u64,
    source_id: u64,
) -> PendingOutputMigration {
    let request_id = playback_revision;
    let (target_tx, target_rx) = tokio::sync::oneshot::channel();
    let (handle, events) = spawn_migration_worker(move |event_tx| async move {
        let mut prepared = Player::prepare_track_with_id(entry, track_id, request_id).await?;
        Player::validate_prepared_track(&prepared)?;
        let _ = event_tx.send(OutputMigrationEvent::Ready);
        let target = target_rx
            .await
            .map_err(|_| anyhow::anyhow!("output migration was cancelled"))?;
        tokio::task::spawn_blocking(move || {
            prepared
                .apply_prepared_seek(target)
                .map_err(|error| anyhow::anyhow!("output migration seek failed: {error:?}"))?;
            Player::validate_prepared_track(&prepared)?;
            Ok::<PreparedTrack, anyhow::Error>(prepared)
        })
        .await?
    });
    PendingOutputMigration {
        candidate,
        playback_revision,
        source_id,
        target_tx: Some(target_tx),
        events,
        events_open: true,
        handle: Some(handle),
        suspended: false,
        cancelled: false,
    }
}

fn cancel_output_migration(
    migration: &mut PendingOutputMigration,
    player: &mut Player,
    inbox: &ControlInbox,
) {
    migration.cancelled = true;
    migration.target_tx.take();
    if migration.suspended {
        release_output_migration_suspension(player, inbox, migration.source_id);
        migration.suspended = false;
    }
}

fn release_output_migration_suspension(player: &mut Player, inbox: &ControlInbox, source_id: u64) {
    // Controls publish their intended state while holding these locks.
    // Releasing under the same locks makes the last-arriving Pause win.
    let coordinator = inbox.coordinator.lock().unwrap();
    let state = inbox.state.lock().unwrap();
    if player.current_source_id() == source_id {
        let current_revision = coordinator.current();
        let intent = state.latest_intent;
        debug!(
            current_revision,
            ?intent,
            "Releasing cancelled output migration suspension"
        );
        player.release_output_migration(intent == PlaybackIntent::Playing);
    } else {
        player.clear_output_migration_suspension();
    }
}

fn is_startup_exit_event(event: &InboxEvent) -> bool {
    matches!(
        event,
        InboxEvent::Durable {
            event: MediaControlEvent::Stop | MediaControlEvent::Quit,
            ..
        }
    )
}

fn after_output_handoff_guards<R>(
    coordinator: std::sync::MutexGuard<'_, RevisionCoordinator>,
    eof_stamp: std::sync::MutexGuard<'_, crate::bandmix::stream::EofStamp>,
    action: impl FnOnce() -> R,
) -> R {
    drop(eof_stamp);
    drop(coordinator);
    action()
}

async fn cleanup_output_migration(
    pending_output: &mut Option<PendingOutputMigration>,
    player: &mut Player,
    inbox: &ControlInbox,
) {
    if let Some(mut migration) = pending_output.take() {
        cancel_output_migration(&mut migration, player, inbox);
        if let Some(handle) = migration.handle.take() {
            match handle.await {
                Ok(Ok(_)) => debug!("Output migration worker reaped during player cleanup"),
                Ok(Err(error)) => debug!("Cancelled output migration failed: {error:#}"),
                Err(error) if error.is_cancelled() => {
                    warn!("Output migration worker was unexpectedly cancelled")
                }
                Err(error) => warn!("Output migration worker ended abnormally: {error}"),
            }
        }
    }
}

fn spawn_preparation(selection: TrackSelection, request_id: u64) -> PendingPreparation {
    PendingPreparation {
        request_id,
        track_id: Some(selection.track_id),
        started_at: Instant::now(),
        slow_reported: false,
        handle: tokio::spawn(async move {
            Player::prepare_track_with_id(selection.entry, Some(selection.track_id), request_id)
                .await
        }),
    }
}

fn abort_preparation(preparation: PendingPreparation, kind: &'static str) {
    debug!(
        operation = "preparation_cancelled",
        kind,
        request_revision = preparation.request_id,
        track_id = ?preparation.track_id,
        elapsed_ms = preparation.started_at.elapsed().as_millis() as u64,
        "Cancelling preparation task"
    );
    abort_and_reap_outer_task(preparation.handle, kind);
}

fn cleanup_pending_preparations(
    pending_load: &mut Option<PendingPreparation>,
    pending_seek: &mut Option<PendingPreparation>,
) {
    if let Some(preparation) = pending_load.take() {
        abort_preparation(preparation, "load during player cleanup");
    }
    if let Some(preparation) = pending_seek.take() {
        abort_preparation(preparation, "hard seek during player cleanup");
    }
}

fn abort_and_reap_outer_task<T>(handle: tokio::task::JoinHandle<T>, kind: &'static str)
where
    T: Send + 'static,
{
    handle.abort();
    // Aborting the outer async task does not interrupt spawn_blocking decoder
    // work. Reap the outer JoinHandle on a detached task. The inner blocking
    // operation cannot be interrupted or reaped through this handle.
    tokio::spawn(async move {
        match handle.await {
            Ok(_) => debug!("Aborted {kind} preparation task reaped"),
            Err(error) if error.is_cancelled() => {
                debug!("Aborted {kind} preparation task cancelled")
            }
            Err(error) => warn!("Aborted {kind} preparation task ended: {error}"),
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingNaturalAdvance {
    revision: u64,
    source_id: u64,
    origin: NaturalOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NaturalOrigin {
    Eof,
    LoadFailure,
}

#[derive(Debug, Clone, Copy)]
enum SeekRequest {
    By(i128),
    Position(Duration),
}

struct DeferredSeek {
    request: SeekRequest,
    revision: u64,
}

const SEEK_IDLE_TIMEOUT: Duration = Duration::from_millis(350);
const SEEK_TAP_SECONDS: u64 = 5;
const SEEK_REPEAT_SCALE: f64 = 0.5;
const SEEK_MAX_SECONDS: u64 = 16;

#[derive(Default)]
struct SeekAcceleration {
    last_direction: Option<SeekDirection>,
    last_event: Option<Instant>,
    repeats: u32,
}

impl SeekAcceleration {
    fn next_delta(&mut self, direction: SeekDirection, now: Instant) -> i128 {
        let is_repeat = self.last_direction == Some(direction)
            && self
                .last_event
                .is_some_and(|last_event| now.duration_since(last_event) <= SEEK_IDLE_TIMEOUT);
        let repeats = if is_repeat {
            self.repeats.saturating_add(1)
        } else {
            0
        };
        self.repeats = repeats;

        // Increase smoothly with each same-direction repeat, quantized to whole seconds.
        // The tap is 5s, and the logarithmic curve is capped at 16s per event.
        let seconds = (SEEK_TAP_SECONDS as f64
            * (1.0 + (1.0 + repeats as f64).ln() * SEEK_REPEAT_SCALE))
            .round()
            .min(SEEK_MAX_SECONDS as f64) as u64;

        self.last_direction = Some(direction);
        self.last_event = Some(now);

        let delta = Duration::from_secs(seconds).as_nanos() as i128;
        match direction {
            SeekDirection::Forward => delta,
            SeekDirection::Backward => -delta,
        }
    }
}

pub(crate) type CompletedSeekEofKey = (u64, Option<u32>, u64, u64);

struct ControlInbox {
    state: Mutex<ControlInboxState>,
    notify: tokio::sync::Notify,
    coordinator: Arc<Mutex<RevisionCoordinator>>,
    request_revision: Arc<std::sync::atomic::AtomicU64>,
    seek_pending_revision: Arc<std::sync::atomic::AtomicU64>,
    eof_stamp: Arc<Mutex<crate::bandmix::stream::EofStamp>>,
    withheld_seek_eof: Mutex<VecDeque<crate::bandmix::stream::TrackFinished>>,
    completed_seek_eof: Mutex<HashSet<CompletedSeekEofKey>>,
    failed_seek_revision: Arc<std::sync::atomic::AtomicU64>,
}

struct ControlInboxState {
    queue: VecDeque<QueuedControl>,
    seek: Option<SeekRequest>,
    seek_revision: Option<u64>,
    seek_acceleration: SeekAcceleration,
    latest_intent: PlaybackIntent,
}

#[derive(Debug)]
enum QueuedControl {
    User {
        event: MediaControlEvent,
        revision: u64,
    },
    Natural(PendingNaturalAdvance),
}

#[derive(Debug)]
enum InboxEvent {
    Durable {
        event: MediaControlEvent,
        revision: u64,
    },
    SeekToken {
        request: SeekRequest,
        revision: u64,
    },
    Natural(PendingNaturalAdvance),
}

impl ControlInbox {
    fn restore_front(&self, mut events: Vec<InboxEvent>) {
        let current = self.coordinator.lock().unwrap().current();
        let mut state = self.state.lock().unwrap();
        while let Some(event) = events.pop() {
            match event {
                InboxEvent::SeekToken { request, revision } => {
                    if revision == current
                        && state
                            .seek_revision
                            .is_none_or(|existing| revision > existing)
                    {
                        state.seek = Some(request);
                        state.seek_revision = Some(revision);
                    }
                }
                InboxEvent::Durable { event, revision } => {
                    state
                        .queue
                        .push_front(QueuedControl::User { event, revision });
                }
                InboxEvent::Natural(natural) => {
                    state.queue.push_front(QueuedControl::Natural(natural));
                }
            }
        }
        self.notify.notify_one();
    }

    fn take_queued_for_startup_exit(&self) -> Vec<InboxEvent> {
        let mut state = self.state.lock().unwrap();
        let mut events = Vec::new();
        if let Some(request) = state.seek.take() {
            events.push(InboxEvent::SeekToken {
                request,
                revision: state.seek_revision.take().unwrap_or_default(),
            });
        }
        events.extend(state.queue.drain(..).map(|control| match control {
            QueuedControl::User { event, revision } => InboxEvent::Durable { event, revision },
            QueuedControl::Natural(natural) => InboxEvent::Natural(natural),
        }));
        events
    }
}

impl ControlInbox {
    pub(crate) fn new(initial: impl IntoIterator<Item = MediaControlEvent>) -> Self {
        let coordinator = Arc::new(Mutex::new(RevisionCoordinator::new()));
        let state = ControlInboxState {
            queue: VecDeque::new(),
            seek: None,
            seek_revision: None,
            seek_acceleration: SeekAcceleration::default(),
            latest_intent: PlaybackIntent::Playing,
        };

        let inbox = Self {
            state: Mutex::new(state),
            notify: tokio::sync::Notify::new(),
            coordinator,
            request_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            seek_pending_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            eof_stamp: Arc::new(Mutex::new(crate::bandmix::stream::EofStamp::default())),
            withheld_seek_eof: Mutex::new(VecDeque::new()),
            completed_seek_eof: Mutex::new(HashSet::new()),
            failed_seek_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        for event in initial {
            inbox.push_inner(event, false);
        }
        inbox
    }

    pub(crate) fn push(&self, event: MediaControlEvent) {
        self.push_inner(event, true);
    }

    #[cfg(test)]
    fn clear_seek_pending_revision(&self, revision: u64) {
        let mut stamp = self.eof_stamp.lock().unwrap();
        if stamp.request_revision == revision && stamp.seek_pending_revision == revision {
            stamp.seek_pending_revision = 0;
            let _ = self.seek_pending_revision.compare_exchange(
                revision,
                0,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }

    fn push_inner(&self, event: MediaControlEvent, notify: bool) {
        self.push_inner_with_hook(event, notify, || {});
    }

    #[cfg(test)]
    fn push_inner_for_test(&self, event: MediaControlEvent, between_stores: impl FnOnce()) {
        let mut between_stores = Some(between_stores);
        self.push_inner_with_hook(event, false, || {
            if let Some(hook) = between_stores.take() {
                hook();
            }
        });
    }

    fn push_inner_with_hook(
        &self,
        event: MediaControlEvent,
        notify: bool,
        mut between_stores: impl FnMut(),
    ) {
        let mut coordinator = self.coordinator.lock().unwrap();
        let mut state = self.state.lock().unwrap();

        state.latest_intent = match event {
            MediaControlEvent::Play => PlaybackIntent::Playing,
            MediaControlEvent::Pause => PlaybackIntent::Paused,
            MediaControlEvent::Stop | MediaControlEvent::Quit => PlaybackIntent::Paused,
            MediaControlEvent::Toggle => match state.latest_intent {
                PlaybackIntent::Playing => PlaybackIntent::Paused,
                PlaybackIntent::Paused => PlaybackIntent::Playing,
            },
            _ => state.latest_intent,
        };

        let is_superseding = matches!(
            event,
            MediaControlEvent::Next
                | MediaControlEvent::Previous
                | MediaControlEvent::Toggle
                | MediaControlEvent::Stop
                | MediaControlEvent::Quit
                | MediaControlEvent::Pause
                | MediaControlEvent::Seek(_)
                | MediaControlEvent::SeekBy(_, _)
                | MediaControlEvent::SetPosition(_)
        );

        if is_superseding {
            let is_seek = matches!(
                event,
                MediaControlEvent::Seek(_)
                    | MediaControlEvent::SeekBy(_, _)
                    | MediaControlEvent::SetPosition(_)
            );
            let prior = coordinator.pending_natural;
            let revision = coordinator.advance();
            if is_seek {
                self.withheld_seek_eof.lock().unwrap().clear();
                self.completed_seek_eof.lock().unwrap().clear();
                self.failed_seek_revision
                    .store(0, std::sync::atomic::Ordering::SeqCst);
            } else {
                self.withheld_seek_eof.lock().unwrap().clear();
                self.completed_seek_eof.lock().unwrap().clear();
                let _ = self.failed_seek_revision.compare_exchange(
                    revision.saturating_sub(1),
                    0,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            publish_control_freshness(
                &self.request_revision,
                &self.seek_pending_revision,
                &self.eof_stamp,
                revision,
                is_seek,
                &mut between_stores,
            );
            coordinator.clear_natural();
            if !is_seek {
                state.seek = None;
                state.seek_revision = None;
            }
            state
                .queue
                .retain(|queued| !matches!(queued, QueuedControl::Natural(_)));
            if let Some(prior) = prior {
                debug!(
                    operation = "natural_cancelled",
                    request_revision = prior.revision,
                    current_revision = coordinator.current(),
                    source_id = prior.source_id,
                    accepted = false,
                    superseding_event = ?event,
                    "{}",
                    if is_seek { "Cancelled natural advance for seek request" } else { "Cancelled canonical natural advance" }
                );
            }
        }

        let revision = coordinator.current();
        self.request_revision
            .store(revision, std::sync::atomic::Ordering::SeqCst);

        let seek_request_opt = match event {
            MediaControlEvent::Seek(direction) => Some(SeekRequest::By(
                state
                    .seek_acceleration
                    .next_delta(direction, Instant::now()),
            )),
            _ => seek_request(&event),
        };

        if let Some(request) = seek_request_opt {
            let final_request = merge_seek_requests(state.seek.take(), request);
            state.seek = final_request;
            state.seek_revision = Some(revision);
        } else {
            state
                .queue
                .push_back(QueuedControl::User { event, revision });
        }

        drop(state);
        drop(coordinator);
        if notify {
            self.notify.notify_one();
        }
    }

    fn pop(&self) -> Option<InboxEvent> {
        let mut state = self.state.lock().unwrap();
        state
            .seek
            .take()
            .map(|request| InboxEvent::SeekToken {
                request,
                revision: state.seek_revision.take().unwrap_or_default(),
            })
            .or_else(|| {
                state.queue.pop_front().map(|control| match control {
                    QueuedControl::User { event, revision } => {
                        InboxEvent::Durable { event, revision }
                    }
                    QueuedControl::Natural(natural) => InboxEvent::Natural(natural),
                })
            })
    }

    async fn recv(&self) -> InboxEvent {
        loop {
            let notified = self.notify.notified();
            if let Some(event) = self.pop() {
                return event;
            }
            notified.await;
        }
    }

    fn enqueue_natural_advance_locked(
        &self,
        coordinator: &mut RevisionCoordinator,
        state: &mut ControlInboxState,
        natural: PendingNaturalAdvance,
    ) {
        coordinator.set_natural(natural);
        state.queue.push_back(QueuedControl::Natural(natural));
        debug!(
            operation = "natural_enqueued",
            request_revision = natural.revision,
            current_revision = coordinator.current(),
            source_id = natural.source_id,
            accepted = true,
            "Enqueued canonical natural advance"
        );
    }
}

fn seek_request(event: &MediaControlEvent) -> Option<SeekRequest> {
    match event {
        MediaControlEvent::SeekBy(direction, duration) => {
            let delta = duration.as_nanos() as i128;
            Some(SeekRequest::By(match direction {
                SeekDirection::Forward => delta,
                SeekDirection::Backward => -delta,
            }))
        }
        MediaControlEvent::SetPosition(souvlaki::MediaPosition(position)) => {
            Some(SeekRequest::Position(*position))
        }
        _ => None,
    }
}

fn publish_control_freshness(
    request_revision: &std::sync::atomic::AtomicU64,
    seek_pending_revision: &std::sync::atomic::AtomicU64,
    eof_stamp: &Mutex<crate::bandmix::stream::EofStamp>,
    revision: u64,
    is_seek: bool,
    between_stores: impl FnOnce(),
) {
    {
        let mut stamp = eof_stamp.lock().unwrap();
        stamp.seek_pending_revision = if is_seek { revision } else { 0 };
        stamp.request_revision = revision;
    }
    seek_pending_revision.store(
        if is_seek { revision } else { 0 },
        std::sync::atomic::Ordering::SeqCst,
    );
    between_stores();
    request_revision.store(revision, std::sync::atomic::Ordering::SeqCst);
}

fn commit_with_disposition<R, T>(
    coordinator: &RevisionCoordinator,
    revision: u64,
    resource: &mut R,
    commit: impl FnOnce(&mut R) -> T,
    disposition: impl FnOnce(&mut R, &T),
) -> Option<T> {
    if coordinator.accepts(revision) {
        let result = commit(resource);
        disposition(resource, &result);
        Some(result)
    } else {
        None
    }
}

fn commit_loaded_track<R, T>(
    coordinator: &RevisionCoordinator,
    revision: u64,
    resource: &mut R,
    commit: impl FnOnce(&mut R) -> T,
    succeeded: impl FnOnce(&T) -> bool,
    disposition: impl FnOnce(&mut R, &T),
    mark_loaded: impl FnOnce(&mut R),
) -> Option<T> {
    if coordinator.accepts(revision) {
        let result = commit(resource);
        if succeeded(&result) {
            disposition(resource, &result);
            mark_loaded(resource);
        }
        Some(result)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn accepts_finished_source(
    source_id: u64,
    current_source_id: u64,
    request_revision: u64,
    coordinator: &RevisionCoordinator,
    has_loaded_track: bool,
    intent: PlaybackIntent,
    emitted_during_seek: bool,
    seek_state_revision: u64,
) -> bool {
    source_id == current_source_id
        && coordinator.accepts(request_revision)
        && has_loaded_track
        && intent == PlaybackIntent::Playing
        && !emitted_during_seek
        && seek_state_revision == 0
}

fn dispatch_deferred_seek<T>(
    inbox: &ControlInbox,
    deferred: &DeferredSeek,
    find_track: impl FnOnce() -> Option<T>,
    start: impl FnOnce(u64, T),
    missing_track: impl FnOnce(u64),
) -> bool {
    let (found_track, revision) = {
        let coordinator = inbox.coordinator.lock().unwrap();
        if !coordinator.accepts(deferred.revision) {
            return false;
        }
        let revision = coordinator.current();
        let track = find_track();
        if let Some(track) = track {
            start(revision, track);
            (true, revision)
        } else {
            (false, revision)
        }
    };
    if !found_track {
        missing_track(revision);
    }
    true
}

fn attach_player_eof_stamp(inbox: &ControlInbox, player: &mut Player) {
    player.set_eof_stamp(Arc::clone(&inbox.eof_stamp));
}

fn accepts_natural(
    natural: PendingNaturalAdvance,
    current_source_id: u64,
    coordinator: &RevisionCoordinator,
    has_loaded_track: bool,
    intent: PlaybackIntent,
) -> bool {
    coordinator.pending_natural == Some(natural)
        && coordinator.accepts(natural.revision)
        && intent == PlaybackIntent::Playing
        && match natural.origin {
            NaturalOrigin::Eof => has_loaded_track && natural.source_id == current_source_id,
            NaturalOrigin::LoadFailure => !has_loaded_track,
        }
}

#[allow(clippy::too_many_arguments)]
fn eof_transaction(
    coordinator: &mut RevisionCoordinator,
    state: &mut ControlInboxState,
    finished_source_id: u64,
    finished_track_id: Option<u32>,
    current_source_id: u64,
    request_revision: u64,
    has_loaded_track: bool,
    intent: PlaybackIntent,
    emitted_during_seek: bool,
    seek_state_revision: u64,
    mut mark: impl FnMut(Option<u32>),
    mut enqueue: impl FnMut(&mut RevisionCoordinator, &mut ControlInboxState, PendingNaturalAdvance),
) -> bool {
    let natural = PendingNaturalAdvance {
        revision: request_revision,
        source_id: finished_source_id,
        origin: NaturalOrigin::Eof,
    };
    if !accepts_finished_source(
        finished_source_id,
        current_source_id,
        request_revision,
        coordinator,
        has_loaded_track,
        intent,
        emitted_during_seek,
        seek_state_revision,
    ) {
        return false;
    }
    if coordinator.pending_natural == Some(natural)
        || state
            .queue
            .iter()
            .any(|queued| matches!(queued, QueuedControl::Natural(prior) if *prior == natural))
    {
        return false;
    }
    mark(finished_track_id);
    enqueue(coordinator, state, natural);
    true
}

fn resolve_failed_seek_eof(
    inbox: &ControlInbox,
    finished: crate::bandmix::stream::TrackFinished,
    current_source_id: u64,
    has_loaded_track: bool,
    intent: PlaybackIntent,
    mark: impl FnMut(Option<u32>),
    enqueue: impl FnMut(&mut RevisionCoordinator, &mut ControlInboxState, PendingNaturalAdvance),
) -> bool {
    let mut coordinator = inbox.coordinator.lock().unwrap();
    let mut state = inbox.state.lock().unwrap();
    let failed = inbox
        .failed_seek_revision
        .load(std::sync::atomic::Ordering::SeqCst)
        == finished.request_revision;
    if !failed
        || finished.request_revision != coordinator.current()
        || finished.seek_state_revision != finished.request_revision
        || finished.source_id != current_source_id
    {
        return false;
    }
    let key = (
        finished.source_id,
        finished.track_id,
        finished.request_revision,
        finished.seek_state_revision,
    );
    if inbox.completed_seek_eof.lock().unwrap().contains(&key) {
        return false;
    }
    let recovered = eof_transaction(
        &mut coordinator,
        &mut state,
        finished.source_id,
        finished.track_id,
        current_source_id,
        finished.request_revision,
        has_loaded_track,
        intent,
        false,
        0,
        mark,
        enqueue,
    );
    drop(state);
    drop(coordinator);
    if recovered {
        inbox.completed_seek_eof.lock().unwrap().insert(key);
    }
    recovered
}

fn process_finished_event(
    inbox: &ControlInbox,
    finished: crate::bandmix::stream::TrackFinished,
    current_source_id: u64,
    has_loaded_track: bool,
    intent: PlaybackIntent,
    mark: impl FnMut(Option<u32>),
    enqueue: impl FnMut(&mut RevisionCoordinator, &mut ControlInboxState, PendingNaturalAdvance),
) -> bool {
    if finished.emitted_during_seek {
        let coordinator = inbox.coordinator.lock().unwrap();
        let _state = inbox.state.lock().unwrap();
        if inbox
            .failed_seek_revision
            .load(std::sync::atomic::Ordering::SeqCst)
            == finished.request_revision
        {
            drop(_state);
            drop(coordinator);
            return resolve_failed_seek_eof(
                inbox,
                finished,
                current_source_id,
                has_loaded_track,
                intent,
                mark,
                enqueue,
            );
        }
        let mut held = inbox.withheld_seek_eof.lock().unwrap();
        if inbox
            .seek_pending_revision
            .load(std::sync::atomic::Ordering::SeqCst)
            == finished.request_revision
            && !held.iter().any(|prior| {
                prior.source_id == finished.source_id
                    && prior.request_revision == finished.request_revision
            })
        {
            held.push_back(finished);
        }
        return false;
    }

    let mut coordinator = inbox.coordinator.lock().unwrap();
    let mut state = inbox.state.lock().unwrap();
    eof_transaction(
        &mut coordinator,
        &mut state,
        finished.source_id,
        finished.track_id,
        current_source_id,
        finished.request_revision,
        has_loaded_track,
        intent,
        false,
        finished.seek_state_revision,
        mark,
        enqueue,
    )
}

fn fail_seek_preparation(inbox: &ControlInbox, revision: u64) -> bool {
    let coordinator = inbox.coordinator.lock().unwrap();
    let mut stamp = inbox.eof_stamp.lock().unwrap();
    if coordinator.current() != revision
        || stamp.request_revision != revision
        || stamp.seek_pending_revision != revision
    {
        return false;
    }
    inbox
        .failed_seek_revision
        .store(revision, std::sync::atomic::Ordering::SeqCst);
    stamp.seek_pending_revision = 0;
    let _ = inbox.seek_pending_revision.compare_exchange(
        revision,
        0,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
    true
}

fn resolve_withheld_seek_eof(
    inbox: &ControlInbox,
    current_source_id: u64,
    has_loaded_track: bool,
    intent: PlaybackIntent,
    mut mark: impl FnMut(Option<u32>),
    mut enqueue: impl FnMut(&mut RevisionCoordinator, &mut ControlInboxState, PendingNaturalAdvance),
) -> bool {
    let events: Vec<_> = inbox.withheld_seek_eof.lock().unwrap().drain(..).collect();
    let mut recovered = false;
    for finished in events {
        recovered |= resolve_failed_seek_eof(
            inbox,
            finished,
            current_source_id,
            has_loaded_track,
            intent,
            &mut mark,
            &mut enqueue,
        );
    }
    recovered
}

fn consume_natural_if_current(
    coordinator: &mut RevisionCoordinator,
    natural: PendingNaturalAdvance,
    current_source_id: u64,
    has_loaded_track: bool,
    intent: PlaybackIntent,
    consume: impl FnOnce(&mut RevisionCoordinator),
) -> bool {
    if coordinator.pending_natural == Some(natural)
        && accepts_natural(
            natural,
            current_source_id,
            coordinator,
            has_loaded_track,
            intent,
        )
    {
        consume(coordinator);
        true
    } else {
        false
    }
}

fn cleanup_failed_previous(
    coordinator: &RevisionCoordinator,
    revision: u64,
    pending_load: &mut Option<PendingPreparation>,
    pending_seek: &mut Option<PendingPreparation>,
    pending_seek_source_id: &mut Option<u64>,
    deferred_seek: &mut Option<DeferredSeek>,
    mut rebase: impl FnMut(),
) -> bool {
    let current = coordinator.accepts(revision);
    if !current {
        return false;
    }
    if let Some(preparation) = pending_load.take() {
        abort_preparation(preparation, "load during failed Previous");
    }
    if let Some(preparation) = pending_seek.take() {
        abort_preparation(preparation, "hard seek during failed Previous");
    }
    *pending_seek_source_id = None;
    *deferred_seek = None;
    rebase();
    true
}

struct NaturalEnqueueOutcome {
    accepted: bool,
    current_revision: u64,
    source_id: u64,
    enqueued: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleDisposition {
    Play,
    Pause,
    NoChange,
}

fn toggle_disposition(intent: PlaybackIntent, is_physically_paused: bool) -> ToggleDisposition {
    match intent {
        PlaybackIntent::Playing if is_physically_paused => ToggleDisposition::Play,
        PlaybackIntent::Paused if !is_physically_paused => ToggleDisposition::Pause,
        _ => ToggleDisposition::NoChange,
    }
}

fn play_retry_allowed(coordinator: &RevisionCoordinator, revision: u64) -> bool {
    coordinator.accepts(revision)
        && !matches!(
            coordinator.pending_natural,
            Some(PendingNaturalAdvance {
                revision: pending_revision,
                origin: NaturalOrigin::LoadFailure,
                ..
            }) if pending_revision == revision
        )
}

fn consume_load_failure_natural(
    coordinator: &mut RevisionCoordinator,
    natural: PendingNaturalAdvance,
    current_source_id: u64,
    intent: PlaybackIntent,
    mut cleanup_retry: impl FnMut(),
) -> bool {
    if coordinator.pending_natural == Some(natural)
        && accepts_natural(natural, current_source_id, coordinator, false, intent)
    {
        coordinator.take_natural();
        cleanup_retry();
        true
    } else {
        false
    }
}

fn natural_failure_transaction(
    coordinator: &mut RevisionCoordinator,
    state: &mut ControlInboxState,
    revision: u64,
    source_id: u64,
    intent: PlaybackIntent,
    mut enqueue: impl FnMut(&mut RevisionCoordinator, &mut ControlInboxState, PendingNaturalAdvance),
) -> NaturalEnqueueOutcome {
    let accepted = intent == PlaybackIntent::Playing && coordinator.accepts(revision);
    let current_revision = coordinator.current();
    if accepted {
        enqueue(
            coordinator,
            state,
            PendingNaturalAdvance {
                revision: current_revision,
                source_id,
                origin: NaturalOrigin::LoadFailure,
            },
        );
    }
    NaturalEnqueueOutcome {
        accepted,
        current_revision,
        source_id,
        enqueued: accepted,
    }
}

fn merge_seek_requests(previous: Option<SeekRequest>, request: SeekRequest) -> Option<SeekRequest> {
    match (previous, request) {
        (Some(SeekRequest::By(previous)), SeekRequest::By(delta)) => {
            Some(SeekRequest::By(previous.saturating_add(delta)))
        }
        (Some(SeekRequest::Position(position)), SeekRequest::By(delta)) => {
            Some(SeekRequest::Position(adjust_position(position, delta)))
        }
        (_, request) => Some(request),
    }
}

fn adjust_position(position: Duration, delta: i128) -> Duration {
    if delta >= 0 {
        position.saturating_add(Duration::from_nanos(delta.min(u64::MAX as i128) as u64))
    } else {
        position.saturating_sub(Duration::from_nanos(
            delta
                .checked_abs()
                .unwrap_or(i128::MAX)
                .min(u64::MAX as i128) as u64,
        ))
    }
}

fn apply_non_natural_next(natural: bool, has_loaded_track: &mut bool, mut mark: impl FnMut()) {
    if !natural && *has_loaded_track {
        mark();
        *has_loaded_track = false;
    }
}

fn mark_active_player_for_next(
    natural: bool,
    has_loaded_track: &mut bool,
    player: &Player,
    mut mark: impl FnMut(u32),
) {
    let track_id = player.current_track_id();
    apply_non_natural_next(natural, has_loaded_track, || {
        if let Some(track_id) = track_id {
            mark(track_id);
        }
    });
}

fn persist_heard_track(track_id: Option<u32>) {
    if let Some(track_id) = track_id {
        let _ = discovery::mark_track_heard(track_id);
    }
}

fn initial_load_seek_policy(initial_load: bool, did_track_reset: Option<bool>) -> (bool, bool) {
    (
        initial_load && did_track_reset == Some(false),
        did_track_reset == Some(true),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LookaheadKey {
    revision: u64,
    source_id: u64,
    discovery_generation: u64,
    current_track_id: u32,
    destination: TrackSelection,
}

struct PendingLookahead {
    key: LookaheadKey,
    rx: tokio::sync::oneshot::Receiver<PreparedTrack>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for PendingLookahead {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Retains the active or completed speculative lookahead task for one candidate
/// key. An unchanged `pending.key` (including after worker failure drops the
/// oneshot sender) suppresses repeated attempts on subsequent ticks until an
/// explicit cancellation, fence/key change, or EOF handoff clears `pending`.
struct LookaheadSlot {
    pending: Option<PendingLookahead>,
    permit_gate: Arc<tokio::sync::Semaphore>,
}

impl LookaheadSlot {
    fn new() -> Self {
        Self {
            pending: None,
            permit_gate: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    fn cancel_pending(&mut self) {
        self.pending = None;
    }

    fn cancel_if_fenced(&mut self, current_revision: u64, current_source_id: u64) {
        if self.pending.as_ref().is_some_and(|pending| {
            pending.key.revision != current_revision || pending.key.source_id != current_source_id
        }) {
            self.pending = None;
        }
    }
}

fn try_start_lookahead_with<F, Fut>(slot: &mut LookaheadSlot, key: LookaheadKey, prepare: F) -> bool
where
    F: FnOnce(Entry, Option<u32>, u64, tokio::sync::OwnedSemaphorePermit) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<PreparedTrack>> + Send + 'static,
{
    if let Some(pending) = slot.pending.as_ref() {
        if pending.key == key {
            return false;
        }
        slot.pending = None;
    }
    let Ok(permit) = Arc::clone(&slot.permit_gate).try_acquire_owned() else {
        return false;
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task_key = key.clone();
    debug!(
        operation = "lookahead_attempt",
        request_revision = key.revision,
        source_id = key.source_id,
        current_track_id = key.current_track_id,
        next_track_id = key.destination.track_id,
        discovery_generation = key.discovery_generation,
        "Starting same-album lookahead preparation"
    );
    let handle = tokio::spawn(async move {
        let entry = task_key.destination.entry;
        let next_track_id = task_key.destination.track_id;
        match prepare(entry, Some(next_track_id), task_key.revision, permit).await {
            Ok(prepared) => {
                let _ = tx.send(prepared);
            }
            Err(_error) => {
                warn!(
                    operation = "lookahead_prepare_failed",
                    request_revision = task_key.revision,
                    source_id = task_key.source_id,
                    current_track_id = task_key.current_track_id,
                    next_track_id,
                    discovery_generation = task_key.discovery_generation,
                    "Same-album lookahead preparation failed"
                );
                drop(tx);
            }
        }
    });
    slot.pending = Some(PendingLookahead {
        key,
        rx,
        handle: Some(handle),
    });
    true
}

#[allow(clippy::too_many_arguments)]
fn reconcile_lookahead(
    slot: &mut LookaheadSlot,
    inbox: &ControlInbox,
    player: &Player,
    has_loaded_track: bool,
    playback_state: &PlaybackState,
    pending_load: &Option<PendingPreparation>,
    pending_seek: &Option<PendingPreparation>,
    deferred_seek: &Option<DeferredSeek>,
    pending_output: &Option<PendingOutputMigration>,
    output_snapshot: &crate::audio_manager::AudioSnapshot,
) {
    let (current_revision, has_pending_natural, has_queued_input) = {
        let coordinator = inbox.coordinator.lock().unwrap();
        let state = inbox.state.lock().unwrap();
        (
            coordinator.current(),
            coordinator.pending_natural.is_some(),
            !state.queue.is_empty() || state.seek.is_some(),
        )
    };
    let current_source_id = player.current_source_id();
    slot.cancel_if_fenced(current_revision, current_source_id);

    let busy_or_inactive = !has_loaded_track
        || playback_state.intent != PlaybackIntent::Playing
        || player.is_paused()
        || player.is_dead()
        || player.output_migration_suspended()
        || pending_load.is_some()
        || pending_seek.is_some()
        || deferred_seek.is_some()
        || pending_output.is_some()
        || inbox
            .seek_pending_revision
            .load(std::sync::atomic::Ordering::SeqCst)
            != 0
        || output_snapshot.active_generation == 0
        || player.sink_generation != output_snapshot.active_generation;

    if busy_or_inactive {
        slot.cancel_pending();
        return;
    }

    if player.empty() || has_pending_natural || has_queued_input {
        return;
    }

    let Some((current_entry, current_track_id)) = player.current_track_selection() else {
        slot.cancel_pending();
        return;
    };

    let Some((discovery_generation, destination)) =
        discovery::same_album_next_selection(current_track_id, &current_entry)
    else {
        slot.cancel_pending();
        return;
    };

    let key = LookaheadKey {
        revision: current_revision,
        source_id: current_source_id,
        discovery_generation,
        current_track_id,
        destination,
    };

    let _ = try_start_lookahead_with(slot, key, |entry, track_id, request_id, permit| {
        Player::prepare_track_with_permit(entry, track_id, request_id, Some(permit))
    });
}

fn take_matching_lookahead(
    slot: &mut LookaheadSlot,
    revision: u64,
    current_revision: u64,
    source_id: u64,
    current_track_id: Option<u32>,
    discovery_generation: u64,
    selection: &TrackSelection,
) -> Option<PreparedTrack> {
    let mut pending = slot.pending.take()?;
    if revision != current_revision
        || pending.key.revision != current_revision
        || pending.key.source_id != source_id
        || Some(pending.key.current_track_id) != current_track_id
        || discovery_generation == 0
        || pending.key.discovery_generation != discovery_generation
        || pending.key.destination != *selection
    {
        debug!(
            operation = "lookahead_fallback",
            reason = "key_mismatch",
            request_revision = revision,
            current_revision,
            source_id,
            expected_source_id = pending.key.source_id,
            current_track_id = ?current_track_id,
            next_track_id = selection.track_id,
            expected_next_track_id = pending.key.destination.track_id,
            discovery_generation,
            expected_discovery_generation = pending.key.discovery_generation,
            "Discarding mismatched same-album lookahead"
        );
        return None;
    }

    match pending.rx.try_recv() {
        Ok(prepared) => {
            if prepared.request_id != revision
                || prepared.track_id != Some(selection.track_id)
                || prepared.track != selection.entry
            {
                warn!(
                    operation = "lookahead_fallback",
                    reason = "prepared_mismatch",
                    request_revision = revision,
                    prepared_request_id = prepared.request_id,
                    source_id,
                    current_track_id = ?current_track_id,
                    next_track_id = selection.track_id,
                    prepared_track_id = ?prepared.track_id,
                    discovery_generation,
                    "Discarding lookahead with mismatched prepared metadata"
                );
                return None;
            }
            info!(
                operation = "lookahead_used",
                request_revision = revision,
                source_id,
                current_track_id = ?current_track_id,
                next_track_id = selection.track_id,
                discovery_generation,
                "Reusing ready same-album lookahead"
            );
            Some(prepared)
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
            debug!(
                operation = "lookahead_fallback",
                reason = "unready",
                request_revision = revision,
                source_id,
                current_track_id = ?current_track_id,
                next_track_id = selection.track_id,
                discovery_generation,
                "Lookahead not ready at EOF; falling back to normal preparation"
            );
            None
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            debug!(
                operation = "lookahead_fallback",
                reason = "failed_or_closed",
                request_revision = revision,
                source_id,
                current_track_id = ?current_track_id,
                next_track_id = selection.track_id,
                discovery_generation,
                "Lookahead channel closed at EOF; falling back to normal preparation"
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_navigation_preparation(
    event: MediaControlEvent,
    revision: u64,
    natural: bool,
    selected_track: Option<TrackSelection>,
    discovery_generation: u64,
    player: &mut Player,
    has_loaded_track: &mut bool,
    pending_load: &mut Option<PendingPreparation>,
    current_revision: u64,
    lookahead: Option<&mut LookaheadSlot>,
    spawn_normal: impl FnOnce(TrackSelection, u64) -> PendingPreparation,
    save_cursor: impl FnOnce(),
) {
    if revision != current_revision {
        if let Some(slot) = lookahead {
            slot.cancel_pending();
        }
        return;
    }

    if let Some(selection) = selected_track {
        let prepared_lookahead = lookahead.and_then(|slot| {
            take_matching_lookahead(
                slot,
                revision,
                current_revision,
                player.current_source_id(),
                player.current_track_id(),
                discovery_generation,
                &selection,
            )
        });
        player.invalidate_source();
        *has_loaded_track = false;
        if let Some(preparation) = pending_load.take() {
            abort_preparation(preparation, "load");
        }
        *pending_load = Some(match prepared_lookahead {
            Some(prepared) => PendingPreparation {
                request_id: revision,
                track_id: prepared.track_id,
                started_at: Instant::now(),
                slow_reported: false,
                handle: tokio::spawn(async move { Ok(prepared) }),
            },
            None => spawn_normal(selection, revision),
        });
        save_cursor();
    } else {
        if let Some(slot) = lookahead {
            slot.cancel_pending();
        }
        if matches!(event, MediaControlEvent::Next) && !natural {
            player.invalidate_source();
            *has_loaded_track = false;
            if let Some(preparation) = pending_load.take() {
                abort_preparation(preparation, "load");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_navigation(
    event: MediaControlEvent,
    revision: u64,
    natural: bool,
    player: &mut Player,
    has_loaded_track: &mut bool,
    pending_seek: &mut Option<PendingPreparation>,
    pending_seek_source_id: &mut Option<u64>,
    pending_load: &mut Option<PendingPreparation>,
    current_revision: u64,
    lookahead: Option<&mut LookaheadSlot>,
) -> bool {
    let navigation_started_at = Instant::now();
    let selected_track = match event {
        MediaControlEvent::Next => {
            mark_active_player_for_next(natural, has_loaded_track, player, |track_id| {
                persist_heard_track(Some(track_id));
            });
            discovery::next_selection()
        }
        MediaControlEvent::Previous => discovery::previous_selection(),
        _ => None,
    };

    // A failed Previous is not a navigation. The caller handles the policy for
    // cancelling current work or rebasing the preserved source.
    if selected_track.is_none() && matches!(event, MediaControlEvent::Previous) {
        if let Some(slot) = lookahead {
            slot.cancel_pending();
        }
        return false;
    }

    // Only current events abort pending work.
    if revision == current_revision {
        if let Some(preparation) = pending_seek.take() {
            abort_preparation(preparation, "hard seek");
        }
        *pending_seek_source_id = None;
    }

    // Only current events start work.
    if revision == current_revision && natural {
        debug!(
            operation = "natural_navigation",
            request_revision = revision,
            source_id = player.current_source_id(),
            from_track_id = ?player.current_track_id(),
            next_track_id = ?selected_track.as_ref().map(|selection| selection.track_id),
            elapsed_ms = navigation_started_at.elapsed().as_millis() as u64,
            "Natural advance selection resolved"
        );
    }
    complete_navigation_preparation(
        event,
        revision,
        natural,
        selected_track,
        discovery::current_generation(),
        player,
        has_loaded_track,
        pending_load,
        current_revision,
        lookahead,
        spawn_preparation,
        discovery::save_cursor,
    );
    true
}

fn recover_withheld_seek_eof_if_any(
    inbox: &ControlInbox,
    source_id: u64,
    has_loaded_track: bool,
    intent: PlaybackIntent,
) {
    if resolve_withheld_seek_eof(
        inbox,
        source_id,
        has_loaded_track,
        intent,
        persist_heard_track,
        |coordinator, state, natural| {
            inbox.enqueue_natural_advance_locked(coordinator, state, natural);
        },
    ) {
        inbox.notify.notify_one();
    }
}

#[allow(clippy::too_many_arguments)]
fn record_load_failure(
    inbox: &ControlInbox,
    operation: &'static str,
    revision: u64,
    source_id: u64,
    intent: PlaybackIntent,
    track_id: Option<crate::bandcamp::models::TrackID>,
    preparation_ms: u64,
    detail: Option<&dyn std::fmt::Display>,
) {
    let outcome = {
        let mut coordinator = inbox.coordinator.lock().unwrap();
        let mut state = inbox.state.lock().unwrap();
        natural_failure_transaction(
            &mut coordinator,
            &mut state,
            revision,
            source_id,
            intent,
            |coordinator, state, natural| {
                inbox.enqueue_natural_advance_locked(coordinator, state, natural);
            },
        )
    };
    if let Some(detail) = detail {
        error!(
            operation,
            request_revision = revision,
            current_revision = outcome.current_revision,
            source_id = outcome.source_id,
            track_id = ?track_id,
            preparation_ms,
            accepted = outcome.accepted,
            enqueued = outcome.enqueued,
            "Background load outcome: {detail}"
        );
    } else {
        error!(
            operation,
            request_revision = revision,
            current_revision = outcome.current_revision,
            source_id = outcome.source_id,
            track_id = ?track_id,
            preparation_ms,
            accepted = outcome.accepted,
            enqueued = outcome.enqueued,
            "Background load preparation failed"
        );
    }
    if outcome.enqueued {
        inbox.notify.notify_one();
    }
}

fn maybe_spawn_current_selection(pending_load: &mut Option<PendingPreparation>, revision: u64) {
    if let Some(selection) = discovery::current_selection() {
        *pending_load = Some(spawn_preparation(selection, revision));
    }
}

#[allow(clippy::too_many_arguments)]
async fn shutdown_player(
    playback_state: &mut PlaybackState,
    pending_load: &mut Option<PendingPreparation>,
    pending_seek: &mut Option<PendingPreparation>,
    pending_output: &mut Option<PendingOutputMigration>,
    player: &mut Player,
    inbox: &ControlInbox,
    controls_guard: &mut Option<MediaControlsSession>,
    publish_stopped: bool,
) {
    playback_state.apply_intent(IntentCommand::Pause);
    cleanup_pending_preparations(pending_load, pending_seek);
    player.invalidate_source();
    player.stop();
    discovery::stop();
    if publish_stopped {
        if let Some(ref mut c) = controls_guard {
            if let Err(error) = c.set_playback(MediaPlayback::Stopped) {
                warn!("Failed to publish stopped playback state: {error}");
            }
        }
    }
    cleanup_output_migration(pending_output, player, inbox).await;
}

async fn run_player(
    tui_app: Arc<Mutex<TuiApp>>,
    inbox: Arc<ControlInbox>,
    controls: Option<MediaControlsSession>,
    audio_manager: Arc<crate::audio_manager::AudioManager>,
    mut volume_rx: tokio::sync::watch::Receiver<u8>,
    reactive: Arc<reactive::Bus>,
) -> anyhow::Result<()> {
    let mut controls_guard = controls;

    let mut has_loaded_track = false;
    let mut playback_state = PlaybackState::default();
    let mut initial_load = true;

    Player::enable_caching();

    if let Some(ref mut c) = controls_guard {
        let inbox_for_closure = Arc::clone(&inbox);
        c.attach(move |event: MediaControlEvent| {
            debug!("Event received: {:?}", event);
            inbox_for_closure.push(event);
        })
        .map_err(|error| anyhow::anyhow!("Failed to attach media controls: {error:?}"))?;
    }

    let mut last_track = Entry::default();
    let mut save_timer = tokio::time::interval(Duration::from_millis(500));
    let mut ui_progress_timer = tokio::time::interval(Duration::from_millis(50));
    let mut flash_limiter = reactive::FlashLimiter::default();
    let mut autoplay_retry = tokio::time::interval(Duration::from_millis(250));
    let mut pending_load: Option<PendingPreparation> = None;
    let mut pending_seek: Option<PendingPreparation> = None;
    let mut pending_seek_source_id: Option<u64> = None;
    let mut deferred_seek: Option<DeferredSeek> = None;
    let mut pending_output: Option<PendingOutputMigration> = None;
    let mut failed_output_attempt: Option<(u64, u64, u64)> = None;
    let mut lookahead_slot = LookaheadSlot::new();
    let mut platform_event_timer = tokio::time::interval(Duration::from_millis(15));

    // Wait asynchronously for the first healthy output candidate while still
    // honoring terminal controls. Other controls remain queued until Player is
    // ready, so startup cannot consume an event that the normal loop needs.
    let mut output_changes = audio_manager.subscribe();
    let mut startup_controls = Vec::new();
    let mut logged_startup_failure = None;
    let mut rejected_initial_generation = None;
    let initial_volume = (*volume_rx.borrow_and_update()).min(settings::MASTER_VOLUME_MAX);
    let (initial_candidate, mut player) = loop {
        let startup_app = Arc::clone(&tui_app);
        let candidate = match wait_for_startup_candidate(
            &mut output_changes,
            &inbox,
            &mut startup_controls,
            &mut logged_startup_failure,
            rejected_initial_generation,
            || apply_pending_genre_filter_request(&startup_app, discovery::set_genre_filter_policy),
        )
        .await?
        {
            Some(candidate) => candidate,
            None => return Ok(()),
        };
        let sink = Sink::connect_new(&candidate.mixer);
        sink.pause();
        sink.set_volume(settings::master_volume_gain(initial_volume));
        let player = Player::new_with_output(
            sink,
            candidate.generation,
            Some(candidate.lease.clone()),
            initial_volume,
            true,
        )
        .map_err(|error| {
            error!("Failed to initialize audio player: {error:#}");
            error
        })?;
        let accepted = accept_initial_candidate(&inbox, || {
            let mut gate = audio_manager.selection_gate();
            let accepted = gate.accept_candidate(candidate.generation).is_ok();
            if accepted {
                if let Some(crate::audio_manager::AudioOutputStatus::Failed(_)) = gate
                    .active_candidate()
                    .map(|candidate| candidate.status.clone())
                    .filter(|status| {
                        matches!(status, crate::audio_manager::AudioOutputStatus::Failed(_))
                    })
                {
                    return false;
                }
            }
            let retired = gate.take_retired();
            drop(gate);
            drop(retired);
            accepted
        });
        if accepted {
            break (candidate, player);
        }
        rejected_initial_generation = Some(candidate.generation);
        player.stop();
        continue;
    };
    info!(generation = initial_candidate.generation, desired = ?initial_candidate.desired_device, resolved = %initial_candidate.resolved_device, status = ?initial_candidate.status, "Accepted initial audio output");
    player.set_reactive_bus(Arc::clone(&reactive));
    inbox.restore_front(startup_controls);
    attach_player_eof_stamp(&inbox, &mut player);
    let (finished_tx, mut finished_rx) = tokio::sync::mpsc::channel(1);
    player.set_finished_tx(finished_tx);
    let mut last_loop_at = Instant::now();
    let mut slow_loop_log = SlowLoopLog::default();
    let mut progress_watch = ProgressWatch::default();

    loop {
        let now = Instant::now();
        let gap = now.duration_since(last_loop_at);
        last_loop_at = now;
        if slow_loop_log.should_report(now, gap) {
            warn!(
                operation = "player_loop_gap",
                elapsed_ms = gap.as_millis() as u64,
                source_id = player.current_source_id(),
                track_id = ?player.current_track_id(),
                output_generation = player.sink_generation,
                intent = ?playback_state.intent,
                has_loaded_track,
                pending_load = pending_load.is_some(),
                pending_seek = pending_seek.is_some() || deferred_seek.is_some(),
                pending_output = pending_output.is_some(),
                "Player loop did not run during this interval"
            );
        }
        if gap >= LOOP_GAP_THRESHOLD {
            // A gap between samples is not evidence that audio position stalled.
            progress_watch.observe(now, None);
        }
        apply_pending_genre_filter_request(&tui_app, discovery::set_genre_filter_policy);

        for finished in player.take_finished_events() {
            let started_at = Instant::now();
            let accepted = process_finished_event(
                &inbox,
                finished,
                player.current_source_id(),
                has_loaded_track,
                playback_state.intent,
                persist_heard_track,
                |coordinator, state, natural| {
                    inbox.enqueue_natural_advance_locked(coordinator, state, natural);
                },
            );
            debug!(
                operation = "track_eof_handled",
                request_revision = finished.request_revision,
                source_id = finished.source_id,
                track_id = ?finished.track_id,
                during_seek = finished.emitted_during_seek,
                natural_enqueued = accepted,
                handling_ms = started_at.elapsed().as_millis() as u64,
                "Handled source EOF"
            );
            if accepted {
                inbox.notify.notify_one();
            }
        }
        {
            let current_revision = inbox.coordinator.lock().unwrap().current();
            lookahead_slot.cancel_if_fenced(current_revision, player.current_source_id());
        }

        // Watch borrows retain leases and must be released before entering the
        // manager's synchronous selection gate.
        let snapshot = { output_changes.borrow_and_update().clone() };
        if let Some(migration) = pending_output
            .as_ref()
            .filter(|migration| migration.handle.is_some() && !migration.cancelled)
        {
            let (current_revision, eof_accepted) = {
                let coordinator = inbox.coordinator.lock().unwrap();
                (coordinator.current(), coordinator.pending_natural.is_some())
            };
            if should_cancel_output_migration(
                migration,
                current_revision,
                player.current_source_id(),
                snapshot.request_generation,
                eof_accepted,
            ) {
                let migration = pending_output.as_mut().unwrap();
                let restore = !eof_accepted
                    && migration.playback_revision == current_revision
                    && migration.source_id == player.current_source_id();
                if !restore {
                    cancel_output_migration(migration, &mut player, &inbox);
                }
            }
        }
        if snapshot.active_generation == 0
            && player.sink_generation != 0
            && should_terminate_failed_output(&snapshot)
        {
            error!(generation = player.sink_generation, status = ?snapshot.status, "Active audio output failed");
            player.stop();
            cleanup_pending_preparations(&mut pending_load, &mut pending_seek);
            cleanup_output_migration(&mut pending_output, &mut player, &inbox).await;
            return Err(anyhow::anyhow!("Audio output device became unavailable"));
        }

        if pending_output
            .as_ref()
            .is_some_and(|migration| migration.cancelled && migration.handle.is_none())
        {
            pending_output = None;
        }

        if let Some(migration) = pending_output
            .as_ref()
            .filter(|migration| !migration.cancelled)
        {
            let invalidated = {
                let coordinator = inbox.coordinator.lock().unwrap();
                let state = inbox.state.lock().unwrap();
                coordinator.current() != migration.playback_revision
                    || migration.source_id != player.current_source_id()
                    || migration.candidate.generation != snapshot.request_generation
                    || coordinator.pending_natural.is_some()
                    || !state.queue.is_empty()
                    || state.seek.is_some()
            };
            if invalidated {
                let migration = pending_output.as_mut().unwrap();
                cancel_output_migration(migration, &mut player, &inbox);
            }
        }
        let output_is_current = snapshot.candidate.as_ref().is_some_and(|candidate| {
            snapshot.active_generation != snapshot.request_generation
                && candidate.generation == snapshot.request_generation
        });
        if pending_output.is_none() && output_is_current {
            if let Some(candidate) = snapshot.candidate.filter(|candidate| {
                audio_manager.selection_gate().request_generation() == candidate.generation
            }) {
                let pending_playback = pending_load.is_some()
                    || pending_seek.is_some()
                    || deferred_seek.is_some()
                    || inbox
                        .seek_pending_revision
                        .load(std::sync::atomic::Ordering::SeqCst)
                        != 0;
                let queued_control = {
                    let state = inbox.state.lock().unwrap();
                    !state.queue.is_empty() || state.seek.is_some()
                };
                let (playback_revision, pending_natural) = {
                    let coordinator = inbox.coordinator.lock().unwrap();
                    (coordinator.current(), coordinator.pending_natural.is_some())
                };
                let action = output_candidate_action(
                    has_loaded_track,
                    pending_playback,
                    queued_control,
                    pending_natural,
                    player.current_track_entry().is_some(),
                );
                let failed_attempt = failed_output_attempt_matches(
                    failed_output_attempt,
                    player.current_source_id(),
                    playback_revision,
                    candidate.generation,
                );
                let mut transitioned = false;
                if failed_attempt {
                    debug!(
                        generation = candidate.generation,
                        "Skipping failed output candidate until source or controls change"
                    );
                } else if action == OutputCandidateAction::AdoptWithoutTrack {
                    if adopt_output_candidate_if_ready(
                        &audio_manager,
                        &mut player,
                        &candidate,
                        &inbox,
                        &mut volume_rx,
                    ) {
                        lookahead_slot.cancel_pending();
                        info!(generation = candidate.generation, desired = ?candidate.desired_device, resolved = %candidate.resolved_device, "Adopted output without a loaded track");
                        transitioned = true;
                    }
                } else if should_start_output_migration(
                    action,
                    failed_output_attempt,
                    player.current_source_id(),
                    playback_revision,
                    candidate.generation,
                ) {
                    if let Some((entry, track_id)) = player.current_track_selection() {
                        let revision = inbox.coordinator.lock().unwrap().current();
                        if begin_output_migration_if_ready(
                            &mut pending_output,
                            candidate,
                            entry,
                            Some(track_id),
                            revision,
                            player.current_source_id(),
                        ) {
                            lookahead_slot.cancel_pending();
                        }
                        transitioned = true;
                    }
                }
                if transitioned {
                    continue;
                }
            }
        }

        if has_loaded_track && pending_load.is_none() {
            if let Some(deferred) = deferred_seek.take() {
                if !dispatch_deferred_seek(
                    &inbox,
                    &deferred,
                    || {
                        player
                            .current_track_selection()
                            .map(|(entry, track_id)| TrackSelection { entry, track_id })
                    },
                    |revision, selection| {
                        let target = match deferred.request {
                            SeekRequest::By(delta) => {
                                let position = player.position();
                                adjust_position(position, delta)
                            }
                            SeekRequest::Position(position) => position,
                        };
                        pending_seek_source_id = Some(player.current_source_id());
                        pending_seek = Some(PendingPreparation {
                            request_id: revision,
                            track_id: Some(selection.track_id),
                            started_at: Instant::now(),
                            slow_reported: false,
                            handle: tokio::spawn(async move {
                                let mut prepared = Player::prepare_track_with_id(
                                    selection.entry,
                                    Some(selection.track_id),
                                    revision,
                                )
                                .await?;
                                prepared = tokio::task::spawn_blocking(move || {
                                    prepared
                                        .apply_prepared_seek(target)
                                        .map_err(|e| anyhow::anyhow!("Pre-seek failed: {e:?}"))?;
                                    Ok::<_, anyhow::Error>(prepared)
                                })
                                .await??;
                                Ok(prepared)
                            }),
                        });
                    },
                    |revision| {
                        error!("Seek failed: no current track for hard seek");
                        fail_seek_preparation(&inbox, revision);
                        recover_withheld_seek_eof_if_any(
                            &inbox,
                            player.current_source_id(),
                            has_loaded_track,
                            playback_state.intent,
                        );
                    },
                ) {
                    debug!(
                        "Discarding stale deferred seek (rev {} != {})",
                        deferred.revision,
                        inbox.coordinator.lock().unwrap().current()
                    );
                }
            }
        }

        let migration_wake_is_enabled = migration_wake_enabled(&pending_output);
        tokio::select! {
            biased;
            // 1. Control Events
            event = inbox.recv() => {
                let can_abort_migration = matches!(event, InboxEvent::Natural(_))
                    || matches!(event, InboxEvent::Durable { event: MediaControlEvent::Stop | MediaControlEvent::Quit | MediaControlEvent::Next | MediaControlEvent::Previous | MediaControlEvent::Pause | MediaControlEvent::Toggle | MediaControlEvent::Seek(_) | MediaControlEvent::SeekBy(_, _) | MediaControlEvent::SetPosition(_), .. })
                    || matches!(event, InboxEvent::SeekToken { .. });
                if can_abort_migration {
                    if let Some(migration) = pending_output.as_mut() {
                        cancel_output_migration(migration, &mut player, &inbox);
                        failed_output_attempt = Some((migration.source_id, migration.playback_revision, migration.candidate.generation));
                    }
                }
                if matches!(event, InboxEvent::Natural(_))
                    && pending_output.is_none()
                    && !has_loaded_track
                    && snapshot.active_generation != snapshot.request_generation
                {
                    failed_output_attempt = None;
                }
                match event {
                    InboxEvent::SeekToken { request, revision } => {
                        info!("Media control event dequeued: seek {:?} (rev {})", request, revision);
                        lookahead_slot.cancel_pending();
                        deferred_seek = Some(DeferredSeek { request, revision });
                    }
                    InboxEvent::Natural(natural) => {
                        let mut coordinator = inbox.coordinator.lock().unwrap();
                        let current_source_id = player.current_source_id();

                        if natural.origin == NaturalOrigin::LoadFailure {
                            let accepted = consume_load_failure_natural(
                                &mut coordinator,
                                natural,
                                current_source_id,
                                playback_state.intent,
                                || {
                                    if let Some(preparation) = pending_load.take() {
                                        abort_preparation(preparation, "load failure natural advance");
                                    }
                                },
                            );
                            if accepted {
                                lookahead_slot.cancel_pending();
                                info!(
                                    operation = "natural_consumed",
                                    request_revision = natural.revision,
                                    current_revision = coordinator.current(),
                                    source_id = natural.source_id,
                                    accepted = true,
                                    origin = ?natural.origin,
                                    "Consuming load-failure natural advance"
                                );
                                process_navigation(
                                    MediaControlEvent::Next,
                                    natural.revision,
                                    true,
                                    &mut player,
                                    &mut has_loaded_track,
                                    &mut pending_seek,
                                    &mut pending_seek_source_id,
                                    &mut pending_load,
                                    coordinator.current(),
                                    None,
                                );
                            } else {
                                info!(
                                    operation = "natural_discarded",
                                    request_revision = natural.revision,
                                    current_revision = coordinator.current(),
                                    source_id = natural.source_id,
                                    accepted = false,
                                    origin = ?natural.origin,
                                    "Discarding load-failure natural advance"
                                );
                            }
                        } else if consume_natural_if_current(
                            &mut coordinator,
                            natural,
                            current_source_id,
                            has_loaded_track,
                            playback_state.intent,
                            |coordinator| {
                                coordinator.take_natural();
                            },
                        )
                        {
                            info!(
                                operation = "natural_consumed",
                                request_revision = natural.revision,
                                current_revision = coordinator.current(),
                                source_id = natural.source_id,
                                accepted = true,
                                "Consuming natural advance"
                            );
                            process_navigation(
                                MediaControlEvent::Next,
                                natural.revision,
                                true,
                                &mut player,
                                &mut has_loaded_track,
                                &mut pending_seek,
                                &mut pending_seek_source_id,
                                &mut pending_load,
                                coordinator.current(),
                                Some(&mut lookahead_slot),
                            );
                        } else {
                            debug!(
                                operation = "natural_discarded",
                                request_revision = natural.revision,
                                current_revision = coordinator.current(),
                                source_id = natural.source_id,
                                accepted = false,
                                "Discarding stale natural advance"
                            );
                        }
                    }
                    InboxEvent::Durable { event, revision } => {
                        info!("Media control event received: {:?} (rev {})", event, revision);
                        match event {
                            MediaControlEvent::Play => {
                                info!("Media control action: Play");
                                playback_state.apply_intent(IntentCommand::Play);
                                if has_loaded_track {
                                    if !dispatch_loaded_play(
                                        revision,
                                        &inbox,
                                        &mut player,
                                        &mut pending_output,
                                    ) {
                                        debug!("Stale Play: intent updated but playback not resumed");
                                    }
                                } else if pending_load.is_none() {
                                    let coordinator = inbox.coordinator.lock().unwrap();
                                    if play_retry_allowed(&coordinator, revision) {
                                        if player.empty() {
                                            maybe_spawn_current_selection(&mut pending_load, revision);
                                        }
                                    } else {
                                        debug!("Stale Play: ignoring load start");
                                    }
                                }
                            }
                            MediaControlEvent::Pause => {
                                info!("Media control action: Pause");
                                let accepted = apply_playback_intent_event(
                                    MediaControlEvent::Pause,
                                    revision,
                                    &inbox,
                                    &mut playback_state,
                                    &mut player,
                                    &mut pending_output,
                                    &mut deferred_seek,
                                    &mut pending_load,
                                    &mut pending_seek,
                                    &mut pending_seek_source_id,
                                );
                                if accepted {
                                    lookahead_slot.cancel_pending();
                                    continue;
                                }
                            }
                            MediaControlEvent::Toggle => {
                                info!("Media control action: Toggle");
                                let accepts_revision = apply_playback_intent_event(
                                    MediaControlEvent::Toggle,
                                    revision,
                                    &inbox,
                                    &mut playback_state,
                                    &mut player,
                                    &mut pending_output,
                                    &mut deferred_seek,
                                    &mut pending_load,
                                    &mut pending_seek,
                                    &mut pending_seek_source_id,
                                );
                                if !accepts_revision {
                                    continue;
                                }
                                if playback_state.intent == PlaybackIntent::Paused {
                                    lookahead_slot.cancel_pending();
                                }
                                let next_intent = playback_state.intent;
                                let coordinator = inbox.coordinator.lock().unwrap();
                                if !has_loaded_track {
                                    if next_intent == PlaybackIntent::Playing
                                        && pending_load.is_none()
                                        && player.empty()
                                        && coordinator.accepts(revision)
                                    {
                                        maybe_spawn_current_selection(&mut pending_load, revision);
                                    }
                                } else {
                                    let is_paused = player.is_paused();
                                    if is_paused && pending_load.is_none() && player.empty()
                                        && coordinator.accepts(revision)
                                    {
                                        maybe_spawn_current_selection(&mut pending_load, revision);
                                    }
                                    match toggle_disposition(next_intent, is_paused) {
                                        ToggleDisposition::Play => {
                                            player.play();
                                        }
                                        ToggleDisposition::Pause => player.pause(),
                                        ToggleDisposition::NoChange => {}
                                    }
                                }
                            }
                            event @ (MediaControlEvent::Next | MediaControlEvent::Previous) => {
                                info!("Media control action: {:?}", event);
                                lookahead_slot.cancel_pending();
                                let is_previous = matches!(event, MediaControlEvent::Previous);
                                let coordinator = inbox.coordinator.lock().unwrap();
                                let navigation_succeeded = process_navigation(
                                    event,
                                    revision,
                                    false,
                                    &mut player,
                                    &mut has_loaded_track,
                                    &mut pending_seek,
                                    &mut pending_seek_source_id,
                                    &mut pending_load,
                                    coordinator.current(),
                                    None,
                                );
                                if is_previous && !navigation_succeeded {
                                    let _ = cleanup_failed_previous(
                                        &coordinator,
                                        revision,
                                        &mut pending_load,
                                        &mut pending_seek,
                                        &mut pending_seek_source_id,
                                        &mut deferred_seek,
                                        || {},
                                    );
                                }
                            }

                                MediaControlEvent::Stop => {
                                    info!("Media control action: Stop");
                                    shutdown_player(
                                        &mut playback_state,
                                        &mut pending_load,
                                        &mut pending_seek,
                                        &mut pending_output,
                                        &mut player,
                                        &inbox,
                                        &mut controls_guard,
                                        true,
                                    )
                                    .await;
                                    return Ok(());
                                }
                                MediaControlEvent::Quit => {
                                    info!("Media control action: Quit");
                                    shutdown_player(
                                        &mut playback_state,
                                        &mut pending_load,
                                        &mut pending_seek,
                                        &mut pending_output,
                                        &mut player,
                                        &inbox,
                                        &mut controls_guard,
                                        false,
                                    )
                                    .await;
                                    return Ok(());
                                }
                                _ => {}
                        }
                    }
                }
            }

            _ = platform_event_timer.tick(), if controls_guard.is_some() => {
                if let Some(ref c) = controls_guard {
                    if !c.pump_platform_events() {
                        cleanup_pending_preparations(&mut pending_load, &mut pending_seek);
                        cleanup_output_migration(&mut pending_output, &mut player, &inbox).await;
                        return Ok(());
                    }
                }
            }

            result = next_pending_migration_wake(&mut pending_output), if migration_wake_is_enabled => {
                match result {
                    MigrationWake::Event(Some(OutputMigrationEvent::Ready)) => {
                        let migration = pending_output.as_mut().unwrap();
                        if migration.cancelled {
                            continue;
                        }
                        let current_revision = inbox.coordinator.lock().unwrap().current();
                        if current_revision == migration.playback_revision
                            && player.current_source_id() == migration.source_id
                            && audio_manager.snapshot().request_generation == migration.candidate.generation
                        {
                            player.suspend_for_output_migration();
                            migration.suspended = true;
                            if let Some(target_tx) = migration.target_tx.take() {
                                let _ = target_tx.send(player.position());
                            }
                        } else {
                            cancel_output_migration(migration, &mut player, &inbox);
                        }
                    }
                    MigrationWake::Event(None) => {
                        // The worker result remains owned by its JoinHandle.
                        // Event-stream closure is informational, not completion.
                        pending_output.as_mut().unwrap().events_open = false;
                    }
                    MigrationWake::Joined(Ok(Ok(prepared))) => {
                        let mut migration = pending_output.take().unwrap();
                        migration.handle.take();
                        if migration.cancelled {
                            continue;
                        }
                        let track = prepared.track.clone();
                        let duration = prepared.duration;
                        let candidate = migration.candidate.clone();
                        let mut sink = Some(Sink::connect_new(&candidate.mixer));
                        sink.as_ref().unwrap().pause();
                        let volume = (*volume_rx.borrow_and_update()).min(settings::MASTER_VOLUME_MAX);
                        sink.as_ref()
                            .unwrap()
                            .set_volume(settings::master_volume_gain(volume));
                        let mut coordinator = inbox.coordinator.lock().unwrap();
                        let mut state = inbox.state.lock().unwrap();
                        let eof_stamp = inbox.eof_stamp.lock().unwrap();
                        let mut eof_accepted = false;
                        for finished in player.take_finished_events() {
                            eof_accepted |= eof_transaction(
                                &mut coordinator,
                                &mut state,
                                finished.source_id,
                                finished.track_id,
                                player.current_source_id(),
                                finished.request_revision,
                                has_loaded_track,
                                playback_state.intent,
                                finished.emitted_during_seek,
                                finished.seek_state_revision,
                                persist_heard_track,
                                |coordinator, state, natural| {
                                    inbox.enqueue_natural_advance_locked(coordinator, state, natural);
                                },
                            );
                        }
                        drop(state);
                        if eof_accepted {
                            inbox.notify.notify_one();
                        }
                        let (request_generation, candidate_health) = {
                            let output = audio_manager.snapshot();
                            (output.request_generation, output.candidate.is_some())
                        };
                        let current = coordinator.current() == migration.playback_revision
                            && migration.source_id == player.current_source_id()
                            && request_generation == candidate.generation
                            && candidate_health
                            && coordinator.pending_natural.is_none()
                            && !eof_accepted;
                        let validated_url = Player::validate_prepared_track(&prepared).ok();
                        let mut replaced_output = None;
                        let accepted = if let (true, Some(url)) = (current, validated_url) {
                            let mut gate = audio_manager.selection_gate();
                            let accepted = gate.accept_candidate(candidate.generation).is_ok();
                            if accepted {
                                replaced_output = Some(player.replace_output(
                                    sink.take().unwrap(),
                                    candidate.generation,
                                    candidate.lease.clone(),
                                    Some((prepared, url)),
                                    playback_state.intent == PlaybackIntent::Playing,
                                    volume,
                                ));
                            }
                            let retired = gate.take_retired();
                            drop(gate);
                            drop(retired);
                            accepted
                        } else {
                            false
                        };
                        if accepted {
                            after_output_handoff_guards(coordinator, eof_stamp, || {
                                drop(replaced_output);
                                player.persist_output_cache();
                                failed_output_attempt = None;
                                info!(generation = candidate.generation, playback_revision = migration.playback_revision, source_id = migration.source_id, desired = ?candidate.desired_device, resolved = %candidate.resolved_device, status = ?candidate.status, "Accepted audio output migration");
                                publish_track_update(track, &mut last_track, &mut controls_guard, &tui_app, duration);
                            });
                        } else {
                            drop(coordinator);
                            drop(eof_stamp);
                            drop(replaced_output);
                            sink.take().unwrap().stop();
                            failed_output_attempt = Some((migration.source_id, migration.playback_revision, candidate.generation));
                            if migration.suspended {
                                release_output_migration_suspension(&mut player, &inbox, migration.source_id);
                            }
                        }
                    }
                    MigrationWake::Joined(Ok(Err(_))) => {
                        let mut migration = pending_output.take().unwrap();
                        migration.cancelled = true;
                        error!(
                            operation = "output_migration_failed",
                            generation = migration.candidate.generation,
                            request_revision = migration.playback_revision,
                            source_id = migration.source_id,
                            "Output migration preparation failed"
                        );
                        failed_output_attempt = Some((migration.source_id, migration.playback_revision, migration.candidate.generation));
                        if migration.suspended {
                            release_output_migration_suspension(&mut player, &inbox, migration.source_id);
                            migration.suspended = false;
                        }
                        migration.handle.take();
                    }
                    MigrationWake::Joined(Err(error)) => {
                        let mut migration = pending_output.take().unwrap();
                        migration.cancelled = true;
                        error!(generation = migration.candidate.generation, "Output migration task panicked: {error}");
                        failed_output_attempt = Some((migration.source_id, migration.playback_revision, migration.candidate.generation));
                        if migration.suspended {
                            release_output_migration_suspension(&mut player, &inbox, migration.source_id);
                            migration.suspended = false;
                        }
                        migration.handle.take();
                    }
                }
            }

            changed = volume_rx.changed() => {
                if changed.is_ok() {
                    let volume = (*volume_rx.borrow_and_update()).min(settings::MASTER_VOLUME_MAX);
                    player.set_master_volume(volume);
                }
            }

            changed = output_changes.changed() => {
                if changed.is_err() {
                    warn!("Audio output watch closed; retaining current output");
                    cleanup_output_migration(&mut pending_output, &mut player, &inbox).await;
                    return Err(anyhow::anyhow!("Audio output manager watch closed"));
                }
            }

            // 2. Pending Load Completion
            Some(result) = async {
                if let Some(preparation) = pending_load.as_mut() {
                    Some((preparation.request_id, (&mut preparation.handle).await))
                } else {
                    None
                }
            }, if pending_load.is_some() => {
                let load = pending_load.as_ref().expect("completed load has a pending slot");
                let track_id = load.track_id;
                let preparation_ms = load.started_at.elapsed().as_millis() as u64;
                if let Some(migration) = pending_output.as_mut() {
                    failed_output_attempt = Some((migration.source_id, migration.playback_revision, migration.candidate.generation));
                    cancel_output_migration(migration, &mut player, &inbox);
                }
                match result {
                    (revision, Ok(Ok(mut prepared))) => {
                        let track = prepared.track.clone();
                        let duration = prepared.duration;
                        let commit_started_at = Instant::now();

                        if initial_load && prepared.request_id == revision {
                            if let Some(restore_pos) = player.cached_restore_target(&track.url) {
                                if inbox.coordinator.lock().unwrap().accepts(revision) {
                                    if let Ok(seeked) = tokio::task::spawn_blocking(move || {
                                        let _ = prepared.apply_prepared_seek(restore_pos);
                                        prepared
                                    })
                                    .await
                                    {
                                        prepared = seeked;
                                    } else {
                                        error!("Cached restore seek worker panicked");
                                        pending_load = None;
                                        continue;
                                    }
                                }
                            }
                        }

                        let load_result = {
                            let mut coordinator = inbox.coordinator.lock().unwrap();
                            if prepared.request_id == revision {
                                match commit_loaded_track(&coordinator, revision, &mut player, |player| {
                                    let did_track_reset = discovery::take_did_track_reset();
                                    let (cached_seek, reset_to_zero) =
                                        initial_load_seek_policy(initial_load, did_track_reset);
                                    let result = player.commit_prepared_track(prepared, cached_seek, reset_to_zero);
                                    (result, did_track_reset)
                                }, |result| result.0.is_ok(), |player, result| {
                                    if result.0.is_ok() {
                                        if playback_state.intent == PlaybackIntent::Playing {
                                            player.play();
                                        } else {
                                            player.pause();
                                        }
                                    }
                                }, |_| {
                                    has_loaded_track = true;
                                }) {
                                    None => None,
                                    Some((Ok(_), _did_track_reset)) => {
                                        let current_rev = coordinator.current();
                                        let source_id = player.current_source_id();
                                         Some(Ok((current_rev, source_id)))
                                    }
                                    Some((Err(e), _did_track_reset)) => {
                                        let natural = PendingNaturalAdvance {
                                            revision: coordinator.current(),
                                            source_id: player.current_source_id(),
                                            origin: NaturalOrigin::LoadFailure,
                                        };
                                         let mut state = inbox.state.lock().unwrap();
                                         inbox.enqueue_natural_advance_locked(&mut coordinator, &mut state, natural);
                                        Some(Err(e))
                                    }
                                }
                            } else {
                                None
                            }
                        };

                        match load_result {
                            Some(Ok((current_rev, source_id))) => {
                                debug!(
                                    operation = "load_complete",
                                    request_revision = revision,
                                    current_revision = current_rev,
                                    source_id = source_id,
                                    track_id = ?track_id,
                                    preparation_ms,
                                    commit_ms = commit_started_at.elapsed().as_millis() as u64,
                                    accepted = true,
                                    "Background load complete: {}", track.name
                                );
                                let _published = publish_if_current(&inbox.coordinator, revision, || {
                                initial_load = false;
                                publish_track_update(track, &mut last_track, &mut controls_guard, &tui_app, duration);
                                if let Some(ref mut c) = controls_guard {
                                    let pos = player.position();
                                    let playback = match playback_state.intent {
                                        PlaybackIntent::Playing => MediaPlayback::Playing { progress: Some(souvlaki::MediaPosition(pos)) },
                                        PlaybackIntent::Paused => MediaPlayback::Paused { progress: Some(souvlaki::MediaPosition(pos)) },
                                    };
                                    if let Err(error) = c.set_playback(playback) {
                                        warn!("Failed to publish playback state after load: {:?}", error);
                                    }
                                }
                                });
                            }
                            Some(Err(e)) => {
                                error!(
                                    operation = "load_commit_failed",
                                    request_revision = revision,
                                    current_revision = inbox.coordinator.lock().unwrap().current(),
                                    source_id = player.current_source_id(),
                                    track_id = ?track_id,
                                    preparation_ms,
                                    commit_ms = commit_started_at.elapsed().as_millis() as u64,
                                    accepted = true,
                                    "Failed to commit load: {e}"
                                );
                                inbox.notify.notify_one();
                            }
                            None => {
                                debug!(
                                    operation = "load_rejected",
                                    request_revision = revision,
                                    current_revision = inbox.coordinator.lock().unwrap().current(),
                                    source_id = player.current_source_id(),
                                    track_id = ?track_id,
                                    preparation_ms,
                                    accepted = false,
                                    "Discarding stale load"
                                );
                            }
                        }
                    }
                    (revision, Ok(Err(_))) => {
                        record_load_failure(
                            &inbox,
                            "load_failed",
                            revision,
                            player.current_source_id(),
                            playback_state.intent,
                            track_id,
                            preparation_ms,
                            None,
                        );
                    }
                    (revision, Err(e)) => {
                        record_load_failure(
                            &inbox,
                            "load_panicked",
                            revision,
                            player.current_source_id(),
                            playback_state.intent,
                            track_id,
                            preparation_ms,
                            Some(&e),
                        );
                    }
                }
                pending_load = None;
            }

            Some(result) = async {
                if let Some(preparation) = pending_seek.as_mut() {
                    Some((preparation.request_id, (&mut preparation.handle).await))
                } else {
                    None
                }
            }, if pending_seek.is_some() => {
                let seek = pending_seek.take().expect("completed seek has a pending slot");
                let seek_source_id = pending_seek_source_id.take();
                let track_id = seek.track_id;
                let preparation_ms = seek.started_at.elapsed().as_millis() as u64;
                let current_source_id = player.current_source_id();
                match result {
                    (revision, Ok(Ok(prepared))) => {
                        let track = prepared.track.clone();
                        let duration = prepared.duration;
                        let commit_started_at = Instant::now();

                let seek_result = {
                    let coordinator = inbox.coordinator.lock().unwrap();
                    if coordinator.accepts(revision)
                        && seek_source_id == Some(current_source_id)
                    {
                        let mut eof_stamp = inbox.eof_stamp.lock().unwrap();
                                let commit_result = commit_with_disposition(&coordinator, revision, &mut player, |player| {
                                    player.commit_prepared_track(prepared, false, false)
                                }, |player, result| {
                                    if result.is_ok() {
                                        if playback_state.intent == PlaybackIntent::Playing {
                                            player.play();
                                        } else {
                                            player.pause();
                                        }
                                    }
                                });
                                if commit_result.as_ref().is_some_and(|result| matches!(result, Ok(()))) {
                                    eof_stamp.seek_pending_revision = 0;
                                    let _ = inbox.seek_pending_revision.compare_exchange(
                                        revision,
                                        0,
                                        std::sync::atomic::Ordering::SeqCst,
                                        std::sync::atomic::Ordering::SeqCst,
                                    );
                                }
                                drop(eof_stamp);
                                let current_rev = coordinator.current();
                                if commit_result.as_ref().is_some_and(Result::is_ok) {
                                    inbox.withheld_seek_eof.lock().unwrap().clear();
                                    let _ = inbox.failed_seek_revision.compare_exchange(
                                        revision,
                                        0,
                                        std::sync::atomic::Ordering::SeqCst,
                                        std::sync::atomic::Ordering::SeqCst,
                                    );
                                }
                                Some((commit_result, current_rev))
                            } else {
                                None
                            }
                        };

                        match seek_result {
                            Some((Some(Ok(_)), current_rev)) => {
                                debug!(
                                    operation = "hard_seek_complete",
                                    request_revision = revision,
                                    current_revision = current_rev,
                                    source_id = player.current_source_id(),
                                    track_id = ?track_id,
                                    preparation_ms,
                                    commit_ms = commit_started_at.elapsed().as_millis() as u64,
                                    accepted = true,
                                    "Hard seek complete: {}", track.name
                                );
                                let _published = publish_if_current(&inbox.coordinator, revision, || {
                                    publish_track_update(track, &mut last_track, &mut controls_guard, &tui_app, duration);
                                });
                            }
                            Some((Some(Err(error)), current_rev)) => {
                                fail_seek_preparation(&inbox, revision);
                                    error!(
                                        operation = "hard_seek_commit_failed",
                                        request_revision = revision,
                                        current_revision = current_rev,
                                        source_id = current_source_id,
                                        track_id = ?track_id,
                                        preparation_ms,
                                        commit_ms = commit_started_at.elapsed().as_millis() as u64,
                                        accepted = true,
                                        "Hard seek commit failed: {error}"
                                     );
                                 recover_withheld_seek_eof_if_any(
                                     &inbox,
                                     current_source_id,
                                     has_loaded_track,
                                     playback_state.intent,
                                 );
                            }
                            Some((None, current_rev)) => {
                                debug!(
                                    operation = "hard_seek_rejected",
                                    request_revision = revision,
                                    current_revision = current_rev,
                                    source_id = current_source_id,
                                    accepted = false,
                                    "Discarding stale hard seek"
                                );
                            }
                            None => {
                                debug!(
                                    operation = "hard_seek_rejected",
                                    request_revision = revision,
                                    current_revision = inbox.coordinator.lock().unwrap().current(),
                                    source_id = player.current_source_id(),
                                    accepted = false,
                                    "Discarding stale hard seek"
                                );
                            }
                        }
                    }

                    (revision, Ok(Err(_))) => {
                        fail_seek_preparation(&inbox, revision);
                        error!(
                        operation = "hard_seek_failed",
                        request_revision = revision,
                        current_revision = inbox.coordinator.lock().unwrap().current(),
                        source_id = current_source_id,
                        track_id = ?track_id,
                        preparation_ms,
                        accepted = false,
                        "Hard seek preparation failed"
                    )},
                    (revision, Err(error)) => {
                        fail_seek_preparation(&inbox, revision);
                        error!(
                        operation = "hard_seek_panicked",
                        request_revision = revision,
                        current_revision = inbox.coordinator.lock().unwrap().current(),
                        source_id = current_source_id,
                        track_id = ?track_id,
                        preparation_ms,
                        accepted = false,
                        "Hard seek task panicked: {error}"
                    )},
                }
                recover_withheld_seek_eof_if_any(
                    &inbox,
                    current_source_id,
                    has_loaded_track,
                    playback_state.intent,
                );
            }

            // 3. Track Finished
            Some(_) = finished_rx.recv() => {
                // Durable EOF records are drained at the top of the loop.
            }

            // 4. Periodic Save
            _ = save_timer.tick() => {
                let output_snapshot = audio_manager.snapshot();
                let player_is_dead = player.is_dead()
                    && should_terminate_failed_output(&output_snapshot);
                if player_is_dead {
                    error!("Audio output device failed; stopping the player");
                    lookahead_slot.cancel_pending();
                    player.stop();
                    discovery::stop();
                    if let Some(ref mut c) = controls_guard {
                        if let Err(error) = c.set_playback(MediaPlayback::Stopped) {
                            warn!("Failed to publish stopped playback state: {:?}", error);
                        }
                    }
                    cleanup_pending_preparations(&mut pending_load, &mut pending_seek);
                    cleanup_output_migration(&mut pending_output, &mut player, &inbox).await;
                    return Err(anyhow::anyhow!("Audio output device became unavailable"));
                }
                if has_loaded_track && player.save_position() {
                    trace!("Saved position");
                }
                discovery::save_cache_if_due();
                if let Some(ref mut c) = controls_guard {
                    let player_guard = &player;
                    let pos = player_guard.position();
                    if player_guard.is_paused() {
                        if let Err(error) = c.set_playback(MediaPlayback::Paused { progress: Some(souvlaki::MediaPosition(pos)) }) {
                            warn!("Failed to publish paused playback state: {:?}", error);
                        }
                    } else {
                        if let Err(error) = c.set_playback(MediaPlayback::Playing { progress: Some(souvlaki::MediaPosition(pos)) }) {
                            warn!("Failed to publish playing playback state: {:?}", error);
                        }
                    }
                }
                reconcile_lookahead(
                    &mut lookahead_slot,
                    &inbox,
                    &player,
                    has_loaded_track,
                    &playback_state,
                    &pending_load,
                    &pending_seek,
                    &deferred_seek,
                    &pending_output,
                    &output_snapshot,
                );
            }

            // Keep the visual progress state independent from cache persistence.
            _ = ui_progress_timer.tick() => {
                let now = Instant::now();
                if let Some(load) = &mut pending_load {
                    load.report_if_slow(now, "load");
                }
                if let Some(seek) = &mut pending_seek {
                    seek.report_if_slow(now, "seek");
                }
                if has_loaded_track {
                    let (paused, position, duration) = {
                        let player_guard = &player;
                        (
                            player_guard.is_paused(),
                            player_guard.position(),
                            player_guard.duration(),
                        )
                    };
                    let playing = playback_state.intent == PlaybackIntent::Playing
                        && !paused
                        && pending_load.is_none()
                        && pending_seek.is_none()
                        && deferred_seek.is_none()
                        && inbox.seek_pending_revision.load(std::sync::atomic::Ordering::SeqCst) == 0
                        && !player.output_migration_suspended();
                    let source_id = player.current_source_id();
                    let track_id = player.current_track_id();
                    match progress_watch.observe(now, playing.then_some((source_id, position))) {
                        Some(ProgressEvent::Stalled(elapsed)) => warn!(
                            operation = "playback_position_stalled",
                            source_id,
                            track_id = ?track_id,
                            output_generation = player.sink_generation,
                            position_ms = position.as_millis() as u64,
                            duration_ms = ?duration.map(|d| d.as_millis() as u64),
                            elapsed_ms = elapsed.as_millis() as u64,
                            sink_empty = player.empty(),
                            "Playback position stopped advancing while playing"
                        ),
                        Some(ProgressEvent::Resumed(elapsed)) => info!(
                            operation = "playback_position_resumed",
                            source_id,
                            track_id = ?track_id,
                            position_ms = position.as_millis() as u64,
                            elapsed_ms = elapsed.as_millis() as u64,
                            "Playback position is advancing again"
                        ),
                        None => {}
                    }
                    let cues = if reactive.enabled() {
                        let audio = if playing && reactive.stems_enabled() { player.current_stem_audio() } else { None };
                        reactive.playback_cues(source_id, position, playing, audio.as_ref())
                    } else {
                        reactive::Cues::default()
                    };
                    let cues = flash_limiter.filter(now, source_id, playing, cues);
                    let mut tui_app_guard = tui_app.lock().unwrap();
                    tui_app_guard.update_live_reactive_cues(source_id, playing, now, cues);
                    tui_app_guard.update_paused(paused);
                    tui_app_guard.update_progress(position, duration);
                } else {
                    flash_limiter.filter(now, player.current_source_id(), false, reactive::Cues::default());
                    if reactive.enabled() {
                        reactive.playback_cues(player.current_source_id(), Duration::ZERO, false, None);
                        tui_app.lock().unwrap().update_live_reactive_cues(player.current_source_id(), false, now, reactive::Cues::default());
                    }
                    progress_watch.observe(now, None);
                }
            }

            _ = autoplay_retry.tick(), if playback_state.intent == PlaybackIntent::Playing && !has_loaded_track && pending_load.is_none() => {
                let coordinator = inbox.coordinator.lock().unwrap();
                let revision = coordinator.current();
                if play_retry_allowed(&coordinator, revision) {
                    maybe_spawn_current_selection(&mut pending_load, revision);
                }
            }
        }
    }
}

#[tokio::main]
async fn main() {
    app_main(Args::parse()).await;
}

async fn app_main(args: Args) {
    info!("Starting Bandmix with args: {:?}", args);

    #[cfg(target_os = "windows")]
    if cfg!(target_os = "windows") && args.register_app {
        match windows_app::register_app_identity() {
            Ok(()) => {
                println!("Application identity registered successfully.");
                return;
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Err(error) = windows_app::set_app_id() {
            error!("Failed to set Windows application identity: {error}");
            eprintln!("Failed to set Windows application identity: {error}");
        }
    }

    let Some((log_buffer, _log_guard)) = logging::init_logging() else {
        return;
    };

    let settings = crate::settings::SettingsHandler::load().unwrap_or_else(|e| {
        error!("Failed to load settings: {e}. Using defaults.");
        crate::settings::SettingsHandler::fallback()
    });
    logging::set_log_level(settings.current.observability.log_level);
    let http_timeout_secs = args
        .http_timeout_secs
        .unwrap_or(settings.current.network.request_timeout_secs)
        .clamp(
            settings::HTTP_TIMEOUT_SECS_MIN,
            settings::HTTP_TIMEOUT_SECS_MAX,
        );
    let http_max_retries = args
        .http_max_retries
        .unwrap_or(settings.current.network.max_retries)
        .min(settings::HTTP_MAX_RETRIES_MAX);
    http_client::configure_defaults(Duration::from_secs(http_timeout_secs), http_max_retries);

    discovery::set_blacklist(args.blacklist);
    discovery::set_genre_filter_policy(
        settings.current.discovery.genre_filters.clone(),
        settings.current.discovery.genre_filter_mode,
    );
    if let Err(error) = discovery::start(None, None, None, None) {
        error!("Failed to start discovery: {error}");
        return;
    }

    if let Some(n) = args.seek_back {
        discovery::seek_back(n);
    }

    let reactive = Arc::new(reactive::Bus::default());
    let mut app = TuiApp::new(settings);
    app.enable_reactive_controller(Arc::clone(&reactive));
    let tui_app = Arc::new(Mutex::new(app));
    let inbox = Arc::new(ControlInbox::new([MediaControlEvent::Play]));

    let tui_app_clone = Arc::clone(&tui_app);
    let inbox_for_player = Arc::clone(&inbox);

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Failed to create Tokio runtime");

        rt.block_on(async {
            let controls = match get_media_controls() {
                Ok(c) => Some(c),
                Err(e) => {
                    error!("Failed to init media controls: {e}");
                    None
                }
            };
            let initial_output = tui_app_clone
                .lock()
                .unwrap()
                .settings
                .current
                .audio
                .output_device
                .clone();
            let initial_volume = tui_app_clone
                .lock()
                .unwrap()
                .settings
                .current
                .audio
                .master_volume;
            let (volume_tx, volume_rx) =
                tokio::sync::watch::channel(initial_volume.min(settings::MASTER_VOLUME_MAX));
            let (audio_manager, audio_manager_worker) =
                crate::audio_manager::AudioManager::new_with_device(initial_output);
            let audio_manager = Arc::new(audio_manager);
            let audio_manager_for_player = Arc::clone(&audio_manager);
            if let Ok(mut tui_app) = tui_app_clone.lock() {
                tui_app.set_audio_manager(Arc::clone(&audio_manager));
                tui_app.set_volume_sender(volume_tx);
            }
            let _audio_manager_worker = audio_manager_worker;

            if let Err(e) = run_player(
                tui_app_clone,
                inbox_for_player,
                controls,
                audio_manager_for_player,
                volume_rx,
                reactive,
            )
            .await
            {
                error!("Player error: {e}");
            }
            discovery::save_cursor();
        });
    });

    let tui_app_for_shutdown = Arc::clone(&tui_app);
    if let Err(e) = tui::run(tui_app, inbox, log_buffer) {
        error!("TUI error: {e}");
    }
    let controller = {
        let mut app = tui_app_for_shutdown.lock().unwrap();
        if let Err(e) = app.settings.flush() {
            error!("Failed to flush settings on exit: {e}");
        }
        app.take_reactive_controller()
    };
    drop(controller);
    discovery::save_cursor();
}

/// Run the actual Windows application with a fresh disposable profile, not
/// the installed program's settings, listening history, or model cache.
#[cfg(all(test, windows))]
#[test]
#[ignore = "opens Windows terminal and streams real music into a new disposable profile"]
fn windows_stems_live_trial() {
    let executable = std::env::current_exe().unwrap();
    let root = executable.parent().unwrap();
    assert!(root
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("bandmix-stem-live-")));
    let dir = tempfile::Builder::new()
        .prefix("bandmix-live-profile-")
        .tempdir_in(root)
        .unwrap();
    // On Windows ORT may keep the managed DLL mapped until process exit. The
    // shell harness removes its disposable parent after the process is gone.
    let installed = dir.keep();
    println!("BANDMIX_LIVE_PROFILE={}", installed.display());
    crate::temp::set_trial_root(installed);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(app_main(Args::default()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_buffer::{test_capture_guard, BufferLayer, LogBuffer};
    use tracing_subscriber::prelude::*;

    #[tokio::test]
    async fn pending_preparation_logs_once_at_threshold() {
        let buffer = LogBuffer::new();
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(buffer.clone()));
        let started_at = Instant::now();
        let mut preparation = PendingPreparation {
            request_id: 7,
            track_id: Some(42),
            started_at,
            slow_reported: false,
            handle: tokio::spawn(std::future::pending()),
        };

        {
            let _guard = test_capture_guard();
            tracing::subscriber::with_default(subscriber, || {
                preparation.report_if_slow(
                    started_at + STALL_THRESHOLD - Duration::from_millis(1),
                    "load",
                );
                assert!(buffer.recent(10).is_empty());
                preparation.report_if_slow(started_at + STALL_THRESHOLD, "load");
                preparation.report_if_slow(started_at + STALL_THRESHOLD * 2, "load");
            });
        }

        let lines = buffer.recent(10);
        assert_eq!(lines.len(), 1);
        for field in [
            "operation=preparation_pending",
            "request_revision=7",
            "track_id=Some(42)",
            "elapsed_ms=2000",
            "task_finished=false",
        ] {
            assert!(lines[0].contains(field), "Missing {field}: {}", lines[0]);
        }
        preparation.handle.abort();
        assert!(matches!(preparation.handle.await, Err(error) if error.is_cancelled()));
    }

    #[test]
    fn restored_previous_selection_keeps_cached_seek_enabled() {
        assert_eq!(initial_load_seek_policy(true, Some(false)), (true, false));
        assert_eq!(initial_load_seek_policy(true, Some(true)), (false, true));
        assert_eq!(initial_load_seek_policy(false, Some(false)), (false, false));
    }

    #[test]
    fn seek_merge_accumulates_relative_and_adjusts_absolute() {
        assert!(matches!(
            merge_seek_requests(Some(SeekRequest::By(5)), SeekRequest::By(-2)),
            Some(SeekRequest::By(3))
        ));
        assert!(matches!(
            merge_seek_requests(
                Some(SeekRequest::Position(Duration::from_secs(10))),
                SeekRequest::By(-(3 * 1_000_000_000)),
            ),
            Some(SeekRequest::Position(position)) if position == Duration::from_secs(7)
        ));
    }

    #[test]
    fn seek_acceleration_starts_with_a_five_second_tap() {
        let mut acceleration = SeekAcceleration::default();
        assert_eq!(
            acceleration.next_delta(SeekDirection::Forward, Instant::now()),
            Duration::from_secs(5).as_nanos() as i128
        );
    }

    #[test]
    fn seek_acceleration_repeats_monotonically_and_caps() {
        let mut acceleration = SeekAcceleration::default();
        let start = Instant::now();
        let expected = [5, 7, 8, 8, 9, 9, 10, 10, 10, 11, 11, 11];
        for (index, seconds) in expected.into_iter().enumerate() {
            let delta = acceleration.next_delta(
                SeekDirection::Forward,
                start + Duration::from_millis(index as u64 * 100),
            );
            assert_eq!(delta, Duration::from_secs(seconds).as_nanos() as i128);
        }
        for index in expected.len()..100 {
            assert!(
                acceleration.next_delta(
                    SeekDirection::Forward,
                    start + Duration::from_millis(index as u64 * 100),
                ) <= Duration::from_secs(SEEK_MAX_SECONDS).as_nanos() as i128
            );
        }
    }

    #[test]
    fn seek_acceleration_resets_after_idle_and_direction_change() {
        let mut acceleration = SeekAcceleration::default();
        let start = Instant::now();
        acceleration.next_delta(SeekDirection::Forward, start);
        assert_eq!(
            acceleration.next_delta(SeekDirection::Forward, start + Duration::from_millis(100)),
            Duration::from_secs(7).as_nanos() as i128
        );
        assert_eq!(
            acceleration.next_delta(SeekDirection::Forward, start + Duration::from_millis(451)),
            Duration::from_secs(5).as_nanos() as i128
        );
        assert_eq!(
            acceleration.next_delta(SeekDirection::Backward, start + Duration::from_millis(500)),
            -(Duration::from_secs(5).as_nanos() as i128)
        );
    }

    #[test]
    fn explicit_seek_by_is_unchanged() {
        assert!(matches!(
            seek_request(&MediaControlEvent::SeekBy(
                SeekDirection::Backward,
                Duration::from_secs(7),
            )),
            Some(SeekRequest::By(delta)) if delta == -(Duration::from_secs(7).as_nanos() as i128)
        ));
    }
}

#[cfg(test)]
mod coordinator_tests;
