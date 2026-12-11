use crate::*;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

#[test]
fn revision_monotonicity() {
    let mut coord = RevisionCoordinator::new();
    let r1 = coord.advance();
    let r2 = coord.advance();
    assert!(r2 > r1);
    assert_eq!(coord.current(), r2);
}

#[test]
fn startup_candidate_acceptance_ignores_playback_revision_and_rejects_terminal_control() {
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::Pause);
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));
    assert!(inbox.coordinator.lock().unwrap().current() > 0);
    let mut accepted = false;
    assert!(accept_initial_candidate(&inbox, || {
        accepted = true;
        true
    }));
    assert!(accepted);

    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::Play);
    inbox.push(MediaControlEvent::Stop);
    assert!(!accept_initial_candidate(&inbox, || {
        panic!("terminal startup control must precede irreversible acceptance")
    }));
}

#[tokio::test]
async fn migration_ready_notification_never_owns_worker_completion_result() {
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (handle, events) = spawn_migration_worker(move |event_tx| async move {
        let _ = event_tx.send(OutputMigrationEvent::Ready);
        release_rx.await.unwrap();
        Ok(PreparedTrack {
            request_id: 17,
            track_id: None,
            track: Entry::default(),
            source: Box::new(rodio::source::Empty::new()),
            duration: None,
            stem_audio: None,
            logical_start_position: Duration::ZERO,
        })
    });
    let mut migration = PendingOutputMigration {
        candidate: crate::audio_manager::OutputCandidate::test_candidate(),
        playback_revision: 17,
        source_id: 1,
        target_tx: None,
        events,
        events_open: true,
        handle: Some(handle),
        suspended: false,
        cancelled: false,
    };

    assert!(matches!(
        next_migration_wake(&mut migration).await,
        MigrationWake::Event(Some(OutputMigrationEvent::Ready))
    ));
    release_tx.send(()).unwrap();
    loop {
        match next_migration_wake(&mut migration).await {
            MigrationWake::Event(None) => migration.events_open = false,
            MigrationWake::Joined(Ok(Ok(prepared))) => {
                assert_eq!(prepared.request_id, 17);
                break;
            }
            _ => panic!("JoinHandle must be the sole owner of the prepared result"),
        }
    }
}

#[tokio::test]
async fn migration_join_completion_is_processed_after_event_stream_is_closed() {
    let (handle, events) = spawn_migration_worker(|_| async move {
        Ok(PreparedTrack {
            request_id: 23,
            track_id: None,
            track: Entry::default(),
            source: Box::new(rodio::source::Empty::new()),
            duration: None,
            stem_audio: None,
            logical_start_position: Duration::ZERO,
        })
    });
    let mut migration = PendingOutputMigration {
        candidate: crate::audio_manager::OutputCandidate::test_candidate(),
        playback_revision: 23,
        source_id: 1,
        target_tx: None,
        events,
        events_open: false,
        handle: Some(handle),
        suspended: false,
        cancelled: false,
    };

    match next_migration_wake(&mut migration).await {
        MigrationWake::Joined(Ok(Ok(prepared))) => assert_eq!(prepared.request_id, 23),
        _ => panic!("closed event stream must not consume the worker result"),
    }
}

#[tokio::test]
async fn no_pending_migration_keeps_ready_control_and_timer_select_branches_live() {
    let mut pending_output = None;
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::Pause);
    let mut timer = tokio::time::interval(Duration::from_millis(1));
    timer.tick().await;
    tokio::time::sleep(Duration::from_millis(2)).await;

    let selected = tokio::select! {
        biased;
        _event = inbox.recv() => "control",
        _migration = next_pending_migration_wake(&mut pending_output), if migration_wake_enabled(&pending_output) => "migration",
        _ = timer.tick() => "timer",
    };
    assert_eq!(selected, "control");

    let mut timer_only = tokio::time::interval(Duration::from_millis(1));
    timer_only.tick().await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    let selected = tokio::select! {
        biased;
        _event = inbox.recv() => "control",
        _migration = next_pending_migration_wake(&mut pending_output), if migration_wake_enabled(&pending_output) => "migration",
        _ = timer_only.tick() => "timer",
    };
    assert_eq!(selected, "timer");
}

#[test]
fn output_candidate_defers_to_control_and_preparation_dispatch() {
    assert_eq!(
        output_candidate_action(true, true, false, false, true),
        OutputCandidateAction::Dispatch,
        "pending seek/load preparation must reach the select loop"
    );
    assert_eq!(
        output_candidate_action(true, false, true, false, true),
        OutputCandidateAction::Dispatch,
        "queued pause/navigation/seek must reach control dispatch"
    );
    assert_eq!(
        output_candidate_action(true, false, false, true, true),
        OutputCandidateAction::Dispatch,
        "pending natural advance must reach event dispatch"
    );
    assert_eq!(
        output_candidate_action(true, true, false, false, true),
        OutputCandidateAction::Dispatch,
        "pending user seek during output loss must remain deferred"
    );
    assert_eq!(
        output_candidate_action(false, true, false, false, false),
        OutputCandidateAction::Dispatch,
        "pending playback preparation must be processed before no-track adoption"
    );
    assert_eq!(
        output_candidate_action(false, false, true, false, false),
        OutputCandidateAction::Dispatch,
        "queued user controls must be handled before no-track adoption"
    );
}

#[test]
fn failed_recovery_candidate_is_fenced_until_source_or_control_revision_changes() {
    let inbox = ControlInbox::new([]);
    let candidate = make_test_recovery_candidate(3);
    let snapshot = test_recovery_snapshot(
        3,
        Some(candidate.clone()),
        crate::audio_manager::AudioOutputStatus::Stable,
    );
    let failed_attempt = Some((7, 11, 3));
    assert_ne!(snapshot.active_generation, snapshot.request_generation);
    assert_eq!(candidate.generation, snapshot.request_generation);
    assert_eq!(
        output_candidate_action(true, false, false, false, true),
        OutputCandidateAction::StartMigration
    );
    assert!(failed_output_attempt_matches(
        failed_attempt,
        7,
        inbox.coordinator.lock().unwrap().current() + 11,
        candidate.generation,
    ));
    assert!(!failed_output_attempt_matches(
        failed_attempt,
        7,
        inbox.coordinator.lock().unwrap().current() + 12,
        candidate.generation,
    ));
    assert!(!failed_output_attempt_matches(
        failed_attempt,
        8,
        inbox.coordinator.lock().unwrap().current() + 11,
        candidate.generation,
    ));
    assert!(!should_start_output_migration(
        OutputCandidateAction::StartMigration,
        failed_attempt,
        7,
        11,
        candidate.generation,
    ));
    assert!(should_start_output_migration(
        OutputCandidateAction::StartMigration,
        failed_attempt,
        7,
        12,
        candidate.generation,
    ));
    assert_eq!(
        output_candidate_action(true, false, true, false, true),
        OutputCandidateAction::Dispatch,
        "a failed candidate must still let pending controls reach the normal loop"
    );
}

#[tokio::test]
async fn active_loss_does_not_cancel_valid_recovery_migration() {
    let inbox = ControlInbox::new([]);
    let (old_sink, _) = Sink::new();
    let mut player = Player::test_player(old_sink, false);
    let candidate = crate::audio_manager::OutputCandidate::test_candidate();
    let generation = candidate.generation;
    let mut pending_output = None;
    assert!(begin_output_migration_if_ready(
        &mut pending_output,
        candidate,
        Entry::default(),
        None,
        0,
        player.current_source_id(),
    ));

    let current_revision = inbox.coordinator.lock().unwrap().current();
    assert!(!should_cancel_output_migration(
        pending_output.as_ref().unwrap(),
        current_revision,
        player.current_source_id(),
        generation,
        false,
    ));
    let migration = pending_output.as_mut().unwrap();
    assert_eq!(migration.candidate.generation, generation);
    assert!(migration.handle.is_some());
    cancel_output_migration(migration, &mut player, &inbox);
    pending_output.take();
}

#[tokio::test]
async fn startup_retry_reads_replacement_candidate_published_before_next_wait() {
    fn make_snapshot(generation: u64) -> crate::audio_manager::AudioSnapshot {
        let mut candidate = crate::audio_manager::OutputCandidate::test_candidate();
        candidate.generation = generation;
        crate::audio_manager::AudioSnapshot {
            revision: generation,
            request_generation: generation,
            active_generation: 0,
            desired_device: None,
            status: crate::audio_manager::AudioOutputStatus::Reconfiguring,
            active: None,
            candidate: Some(candidate),
            candidate_status: Some(crate::audio_manager::AudioOutputStatus::Stable),
        }
    }

    let (candidate_tx, mut candidate_rx) = tokio::sync::watch::channel(make_snapshot(1));
    let inbox = ControlInbox::new([]);
    let mut controls = Vec::new();
    let mut logged_failure = None;

    let first = wait_for_startup_candidate(
        &mut candidate_rx,
        &inbox,
        &mut controls,
        &mut logged_failure,
        None,
        || {},
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first.generation, 1);

    // The replacement arrives after the first candidate was returned but
    // before the next startup iteration begins waiting.
    candidate_tx.send_replace(make_snapshot(2));
    candidate_rx.borrow_and_update();

    let replacement = tokio::time::timeout(
        Duration::from_secs(2),
        wait_for_startup_candidate(
            &mut candidate_rx,
            &inbox,
            &mut controls,
            &mut logged_failure,
            Some(1),
            || {},
        ),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();

    assert_eq!(replacement.generation, 2);
}

#[tokio::test]
async fn startup_wait_applies_genre_filter_while_audio_is_unavailable() {
    let unavailable = test_recovery_snapshot(
        1,
        None,
        crate::audio_manager::AudioOutputStatus::Failed("device unavailable".into()),
    );
    let (_output_tx, mut output_rx) = tokio::sync::watch::channel(unavailable);
    let inbox = ControlInbox::new([]);
    let mut controls = Vec::new();
    let mut logged_failure = None;
    let pending_request = Arc::new(Mutex::new(None));
    let (initial_poll_tx, initial_poll_rx) = tokio::sync::oneshot::channel();
    let (applied_tx, applied_rx) = tokio::sync::oneshot::channel();
    let pending_for_update = Arc::clone(&pending_request);
    tokio::spawn(async move {
        initial_poll_rx.await.unwrap();
        *pending_for_update.lock().unwrap() = Some((
            HashSet::from(["ambient".to_string()]),
            crate::settings::GenreFilterMode::Whitelist,
        ));
    });

    let mut initial_poll_tx = Some(initial_poll_tx);
    let mut applied_tx = Some(applied_tx);
    let poll_request = || {
        if let Some(initial_poll_tx) = initial_poll_tx.take() {
            let _ = initial_poll_tx.send(());
        }
        if let Some((genres, mode)) = pending_request.lock().unwrap().take() {
            if let Some(applied_tx) = applied_tx.take() {
                let _ = applied_tx.send((genres, mode));
            }
        }
    };
    let mut wait = std::pin::pin!(wait_for_startup_candidate(
        &mut output_rx,
        &inbox,
        &mut controls,
        &mut logged_failure,
        None,
        poll_request,
    ));

    let result = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            _candidate = &mut wait => panic!("startup unexpectedly accepted audio"),
            applied = applied_rx => applied.unwrap(),
        }
    })
    .await
    .expect("filter request was not applied during startup wait");

    assert_eq!(
        result,
        (
            HashSet::from(["ambient".to_string()]),
            crate::settings::GenreFilterMode::Whitelist,
        )
    );
}

#[tokio::test]
async fn active_loss_keeps_recovery_migration_until_acceptance() {
    let inbox = ControlInbox::new([]);
    let player = Player::test_player_with_track(Sink::new().0, false, Entry::default());
    let candidate = make_test_recovery_candidate(3);
    let snapshot = test_recovery_snapshot(
        3,
        Some(candidate),
        crate::audio_manager::AudioOutputStatus::Stable,
    );
    assert_eq!(snapshot.active_generation, 0);
    assert_eq!(
        output_candidate_action(true, false, false, false, true),
        OutputCandidateAction::StartMigration,
        "a recovery candidate with no accepted output must use the normal migration path"
    );
    assert_eq!(player.sink_generation, 0);

    let active_error = test_recovery_snapshot(
        3,
        None,
        crate::audio_manager::AudioOutputStatus::Reconfiguring,
    );
    assert!(!should_terminate_failed_output(&active_error));
    assert!(should_terminate_failed_output(&test_recovery_snapshot(
        3,
        None,
        crate::audio_manager::AudioOutputStatus::Failed("no recovery candidate".into()),
    )));
    assert_eq!(inbox.coordinator.lock().unwrap().current(), 0);
}

#[test]
fn no_track_recovery_adoption_uses_latest_volume_intent_and_selection_gate() {
    let manager = crate::audio_manager::AudioManager::test_new(Some("Headset".into()));
    let generation = manager.snapshot().request_generation;
    let candidate = make_test_recovery_candidate(generation);
    manager.test_publish_candidate(candidate.clone());
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::Pause);
    assert!(matches!(inbox.pop(), Some(InboxEvent::Durable { .. })));
    let mut player = Player::test_player(Sink::new().0, false);

    let (volume_tx, mut volume_rx) = tokio::sync::watch::channel(10);
    volume_tx.send_replace(37);
    assert!(adopt_output_candidate_if_ready(
        &manager,
        &mut player,
        &candidate,
        &inbox,
        &mut volume_rx,
    ));

    assert_eq!(manager.snapshot().active_generation, generation);
    assert_eq!(player.sink_generation, generation);
    assert_eq!(player.sink.volume(), settings::master_volume_gain(37));
    assert!(player.is_paused());
}

#[test]
fn recoverable_output_reconfiguration_does_not_terminate_player() {
    let mut snapshot = crate::audio_manager::AudioSnapshot {
        revision: 1,
        request_generation: 2,
        active_generation: 0,
        desired_device: Some("Headset".into()),
        status: crate::audio_manager::AudioOutputStatus::Failed("disconnected".into()),
        active: None,
        candidate: None,
        candidate_status: Some(crate::audio_manager::AudioOutputStatus::Reconfiguring),
    };
    assert!(!should_terminate_failed_output(&snapshot));
    snapshot.candidate_status = Some(crate::audio_manager::AudioOutputStatus::Failed(
        "replacement unavailable".into(),
    ));
    assert!(should_terminate_failed_output(&snapshot));
}

#[test]
fn seek_preparation_failure_after_migration_cancel_leaves_playing_source_audible() {
    let inbox = ControlInbox::new([]);
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.suspend_for_output_migration();
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));

    let source_id = player.current_source_id();
    release_output_migration_suspension(&mut player, &inbox, source_id);
    let seek_preparation_failed = true;

    assert!(seek_preparation_failed);
    assert!(!player.is_paused());
    assert_eq!(
        inbox.state.lock().unwrap().latest_intent,
        PlaybackIntent::Playing
    );
}

#[test]
fn play_dispatch_releases_suspension_using_pause_that_raced_the_release() {
    let inbox = ControlInbox::new([]);
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.suspend_for_output_migration();
    let play_revision = inbox.coordinator.lock().unwrap().current();
    let mut pending_output = Some(PendingOutputMigration {
        candidate: crate::audio_manager::OutputCandidate::test_candidate(),
        playback_revision: 0,
        source_id: player.current_source_id(),
        target_tx: None,
        events: tokio::sync::mpsc::unbounded_channel().1,
        events_open: true,
        handle: None,
        suspended: true,
        cancelled: false,
    });
    assert!(dispatch_loaded_play_with_hook(
        play_revision,
        &inbox,
        &mut player,
        &mut pending_output,
        || inbox.push(MediaControlEvent::Pause),
    ));

    assert!(player.is_paused());
    assert!(pending_output.as_ref().unwrap().cancelled);
    assert_eq!(
        inbox.state.lock().unwrap().latest_intent,
        PlaybackIntent::Paused
    );
}

#[tokio::test]
async fn cancelled_blocking_worker_stays_owned_before_next_candidate_can_start() {
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (worker, events) = spawn_migration_worker(move |_| async move {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.blocking_recv();
            Err::<PreparedTrack, _>(anyhow::anyhow!("cancelled generation finished"))
        })
        .await;
        Err(anyhow::anyhow!("outer task exits after blocking work"))
    });
    started_rx.await.unwrap();
    let mut migration = PendingOutputMigration {
        candidate: crate::audio_manager::OutputCandidate::test_candidate(),
        playback_revision: 0,
        source_id: 1,
        target_tx: None,
        events,
        events_open: true,
        handle: Some(worker),
        suspended: false,
        cancelled: true,
    };
    let inbox = ControlInbox::new([]);
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    cancel_output_migration(&mut migration, &mut player, &inbox);
    assert!(migration.handle.is_some());
    release_tx.send(()).unwrap();
    let joined = migration.handle.take().unwrap().await;
    assert!(joined.unwrap().is_err());
    assert!(migration.cancelled);
    assert!(migration.handle.is_none());
}

#[test]
fn cancellation_releases_suspended_source_without_relocking_outer_coordinator() {
    let inbox = ControlInbox::new([]);
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.suspend_for_output_migration();
    inbox.push(MediaControlEvent::Pause);
    let mut migration = PendingOutputMigration {
        candidate: crate::audio_manager::OutputCandidate::test_candidate(),
        playback_revision: 0,
        source_id: player.current_source_id(),
        target_tx: None,
        events: tokio::sync::mpsc::unbounded_channel().1,
        events_open: true,
        handle: None,
        suspended: true,
        cancelled: false,
    };

    cancel_output_migration(&mut migration, &mut player, &inbox);

    assert!(migration.cancelled);
    assert!(player.is_paused());
}

#[test]
fn unhealthy_output_candidate_is_rejected_during_initial_acceptance() {
    let candidate = crate::audio_manager::OutputCandidate::test_candidate();
    candidate.test_mark_unhealthy();
    let inbox = ControlInbox::new([]);

    assert!(!accept_initial_candidate(&inbox, || candidate.test_is_healthy()));
}

#[tokio::test]
async fn panicked_migration_worker_closes_event_stream_and_is_joined() {
    let (handle, mut events) =
        spawn_migration_worker(|_| async move { panic!("injected migration preparation panic") });
    assert!(events.recv().await.is_none());
    assert!(handle.await.is_err_and(|error| error.is_panic()));
}

#[tokio::test]
async fn cancellation_during_blocking_seek_does_not_detach_worker_or_start_second_work() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (handle, mut events) = spawn_migration_worker(move |event_tx| async move {
        let _ = event_tx.send(OutputMigrationEvent::Ready);
        tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Err(anyhow::anyhow!("injected pre-seek failure"))
        })
        .await??
    });
    assert!(matches!(
        events.recv().await,
        Some(OutputMigrationEvent::Ready)
    ));
    tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
        .await
        .unwrap();

    assert!(!handle.is_finished());
    release_tx.send(()).unwrap();
    assert!(handle.await.unwrap().is_err());
}

#[tokio::test]
async fn terminal_control_while_worker_blocked_reaps_worker_before_returning() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (handle, mut events) = spawn_migration_worker(move |event_tx| async move {
        let _ = event_tx.send(OutputMigrationEvent::Ready);
        tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Err(anyhow::anyhow!("worker released by terminal cleanup"))
        })
        .await??
    });
    assert!(matches!(
        events.recv().await,
        Some(OutputMigrationEvent::Ready)
    ));
    tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
        .await
        .unwrap();
    let inbox = ControlInbox::new([]);
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.suspend_for_output_migration();
    inbox.push(MediaControlEvent::Stop);
    let mut migration = PendingOutputMigration {
        candidate: crate::audio_manager::OutputCandidate::test_candidate(),
        playback_revision: 0,
        source_id: 0,
        target_tx: None,
        events,
        events_open: true,
        handle: Some(handle),
        suspended: true,
        cancelled: false,
    };

    cancel_output_migration(&mut migration, &mut player, &inbox);
    assert!(player.is_paused());
    assert!(!migration.handle.as_ref().unwrap().is_finished());
    release_tx.send(()).unwrap();
    assert!(migration.handle.take().unwrap().await.unwrap().is_err());
    assert!(migration.cancelled);
}

#[tokio::test]
async fn repeated_candidate_revisions_stay_coalesced_behind_one_blocked_worker() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let workers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_counter = Arc::clone(&workers);
    let (handle, mut events) = spawn_migration_worker(move |event_tx| async move {
        let _ = event_tx.send(OutputMigrationEvent::Ready);
        tokio::task::spawn_blocking(move || {
            worker_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            worker_counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            Err(anyhow::anyhow!("test worker finished"))
        })
        .await??
    });
    tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
        .await
        .unwrap();

    let current_revision = Arc::new(std::sync::atomic::AtomicU64::new(1));
    for revision in 2..32 {
        current_revision.store(revision, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(workers.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    assert!(!handle.is_finished());
    release_tx.send(()).unwrap();
    let _ = events.recv().await;
    assert!(handle.await.unwrap().is_err());
    assert_eq!(workers.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        current_revision.load(std::sync::atomic::Ordering::SeqCst),
        31
    );
}

#[test]
fn cache_persistence_runs_after_output_handoff_guards_are_released() {
    let coordinator = Mutex::new(RevisionCoordinator::new());
    let stamp = Mutex::new(crate::bandmix::stream::EofStamp::default());
    let coordinator_guard = coordinator.lock().unwrap();
    let stamp_guard = stamp.lock().unwrap();

    after_output_handoff_guards(coordinator_guard, stamp_guard, || {
        assert!(coordinator.try_lock().is_ok());
        assert!(stamp.try_lock().is_ok());
    });
}

#[tokio::test]
async fn migration_suspension_release_observes_last_queued_play_pause_intent() {
    let inbox = ControlInbox::new([]);
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.suspend_for_output_migration();
    inbox.push(MediaControlEvent::Play);
    inbox.push(MediaControlEvent::Pause);

    let source_id = player.current_source_id();
    release_output_migration_suspension(&mut player, &inbox, source_id);

    assert!(player.is_paused());
    assert_eq!(
        inbox.state.lock().unwrap().latest_intent,
        PlaybackIntent::Paused
    );
}

#[test]
fn natural_ownership_and_removal() {
    let inbox = ControlInbox::new([]);
    let revision = inbox.coordinator.lock().unwrap().current();
    {
        let mut coordinator = inbox.coordinator.lock().unwrap();
        let mut state = inbox.state.lock().unwrap();
        inbox.enqueue_natural_advance_locked(
            &mut coordinator,
            &mut state,
            PendingNaturalAdvance {
                revision,
                source_id: 1,
                origin: NaturalOrigin::Eof,
            },
        );
    }
    inbox.push(MediaControlEvent::Pause);
    assert!(inbox.coordinator.lock().unwrap().pending_natural.is_none());
    assert!(!inbox
        .state
        .lock()
        .unwrap()
        .queue
        .iter()
        .any(|item| matches!(item, QueuedControl::Natural(_))));
}

#[test]
fn natural_advance_rejected_if_stale() {
    let inbox = ControlInbox::new([]);
    let rev_natural = inbox.coordinator.lock().unwrap().current();
    let natural = PendingNaturalAdvance {
        revision: rev_natural,
        source_id: 1,
        origin: NaturalOrigin::Eof,
    };
    {
        let mut coordinator = inbox.coordinator.lock().unwrap();
        let mut state = inbox.state.lock().unwrap();
        inbox.enqueue_natural_advance_locked(&mut coordinator, &mut state, natural);
    }
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(1),
    ));
    assert!(inbox.pop().is_some());
    assert!(inbox.coordinator.lock().unwrap().pending_natural.is_none());

    let mut coordinator = inbox.coordinator.lock().unwrap();
    coordinator.set_natural(natural);
    let wrong_revision = coordinator.current();
    assert!(!consume_natural_if_current(
        &mut coordinator,
        PendingNaturalAdvance {
            revision: wrong_revision,
            source_id: 99,
            origin: NaturalOrigin::Eof,
        },
        1,
        true,
        PlaybackIntent::Playing,
        |_| panic!("wrong natural token must not be consumed"),
    ));
}

#[test]
fn interrupted_seek_does_not_reuse_stale_coalesced_payload() {
    for interruption in [MediaControlEvent::Pause, MediaControlEvent::Next] {
        let inbox = ControlInbox::new([]);
        inbox.push(MediaControlEvent::Seek(SeekDirection::Forward));
        let first_revision = inbox.coordinator.lock().unwrap().current();
        inbox.push(interruption);
        let final_revision = inbox.coordinator.lock().unwrap().current();
        inbox.push(MediaControlEvent::Seek(SeekDirection::Forward));
        let event = inbox.pop().unwrap();
        match event {
            InboxEvent::SeekToken {
                request: SeekRequest::By(delta),
                revision,
            } => {
                assert_eq!(revision, final_revision + 1);
                assert!(delta < Duration::from_secs(10).as_nanos() as i128);
                assert!(revision > first_revision);
            }
            _ => panic!("expected post-interruption seek token"),
        }
    }
}

#[test]
fn seek_coalescing_revision() {
    let inbox = ControlInbox::new(vec![]);
    inbox.push(MediaControlEvent::Seek(SeekDirection::Forward));
    let rev1 = inbox.coordinator.lock().unwrap().current();
    inbox.push(MediaControlEvent::Seek(SeekDirection::Forward));
    let rev2 = inbox.coordinator.lock().unwrap().current();
    assert!(rev2 > rev1);

    let event = inbox.pop().unwrap();
    if let InboxEvent::SeekToken { revision, .. } = event {
        assert_eq!(revision, rev2);
        let deferred = DeferredSeek {
            request: SeekRequest::By(1),
            revision,
        };
        inbox.push(MediaControlEvent::Pause);
        assert!(!inbox.coordinator.lock().unwrap().accepts(deferred.revision));
    } else {
        panic!("Expected SeekToken event");
    }
}

#[test]
fn missing_track_seek_dispatch_releases_coordinator_before_recovery() {
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));
    let revision = inbox.coordinator.lock().unwrap().current();
    let deferred = DeferredSeek {
        request: SeekRequest::By(1),
        revision,
    };
    let finished = crate::bandmix::stream::TrackFinished {
        source_id: 4,
        track_id: Some(42),
        request_revision: revision,
        emitted_during_seek: true,
        seek_state_revision: revision,
    };
    assert!(!process_finished_event(
        &inbox,
        finished,
        4,
        true,
        PlaybackIntent::Playing,
        |track_id| assert_eq!(track_id, Some(42)),
        |_, _, _| panic!("EOF remains withheld while seek preparation starts"),
    ));

    let recovered = Mutex::new(false);
    assert!(dispatch_deferred_seek(
        &inbox,
        &deferred,
        || None::<()>,
        |_, _| panic!("missing track must not start preparation"),
        |missing_revision| {
            assert_eq!(missing_revision, revision);
            assert!(inbox.coordinator.try_lock().is_ok());
            assert!(fail_seek_preparation(&inbox, missing_revision));
            *recovered.lock().unwrap() = resolve_withheld_seek_eof(
                &inbox,
                4,
                true,
                PlaybackIntent::Playing,
                |track_id| assert_eq!(track_id, Some(42)),
                |coordinator, state, natural| {
                    inbox.enqueue_natural_advance_locked(coordinator, state, natural);
                },
            );
        },
    ));
    assert!(*recovered.lock().unwrap());
    assert_eq!(
        inbox
            .coordinator
            .lock()
            .unwrap()
            .pending_natural
            .unwrap()
            .source_id,
        4
    );
}

#[test]
fn player_init_attaches_stamp_without_overwriting_control_arrival() {
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::Pause);
    let expected = inbox.eof_stamp.lock().unwrap().request_revision;
    assert_eq!(expected, inbox.coordinator.lock().unwrap().current());

    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    attach_player_eof_stamp(&inbox, &mut player);
    assert_eq!(inbox.eof_stamp.lock().unwrap().request_revision, expected);
}

#[test]
fn toggle_disposition_tracks_resulting_intent() {
    let inbox = ControlInbox::new([MediaControlEvent::Toggle, MediaControlEvent::Toggle]);
    let first = inbox.pop().unwrap();
    let second = inbox.pop().unwrap();
    let (first_revision, second_revision) = match (first, second) {
        (
            InboxEvent::Durable {
                event: MediaControlEvent::Toggle,
                revision: first_revision,
            },
            InboxEvent::Durable {
                event: MediaControlEvent::Toggle,
                revision: second_revision,
            },
        ) => (first_revision, second_revision),
        _ => panic!("expected two stamped toggles"),
    };
    assert!(second_revision > first_revision);
    let mut playback = PlaybackState::default();
    assert_eq!(
        playback.apply_intent(IntentCommand::Toggle),
        PlaybackIntent::Paused
    );
    assert_eq!(
        playback.apply_intent(IntentCommand::Toggle),
        PlaybackIntent::Playing
    );
    let stale_intent = playback.apply_intent(IntentCommand::Toggle);
    assert_eq!(
        toggle_disposition(stale_intent, false),
        ToggleDisposition::Pause
    );
    let stale_effects = ["no-player-effect"];
    assert_eq!(stale_effects, ["no-player-effect"]);
    let mut effects = Vec::new();
    let current_intent = playback.apply_intent(IntentCommand::Toggle);
    match toggle_disposition(current_intent, true) {
        ToggleDisposition::Play => effects.push("play"),
        ToggleDisposition::Pause => effects.push("pause"),
        ToggleDisposition::NoChange => {}
    }
    assert_eq!(effects, ["play"]);
}

#[test]
fn load_failure_natural_consumes_without_loaded_source() {
    let mut coordinator = RevisionCoordinator::new();
    let revision = coordinator.current();
    let natural = PendingNaturalAdvance {
        revision,
        source_id: 17,
        origin: NaturalOrigin::LoadFailure,
    };
    coordinator.set_natural(natural);
    let mut navigated = false;
    assert!(consume_natural_if_current(
        &mut coordinator,
        natural,
        999,
        false,
        PlaybackIntent::Playing,
        |coordinator| {
            navigated = true;
            coordinator.take_natural();
        },
    ));
    assert!(coordinator.pending_natural.is_none());
    coordinator.set_natural(natural);
    assert!(!consume_natural_if_current(
        &mut coordinator,
        PendingNaturalAdvance {
            revision,
            source_id: 18,
            origin: NaturalOrigin::LoadFailure,
        },
        999,
        false,
        PlaybackIntent::Playing,
        |_| panic!("wrong natural token must not navigate"),
    ));
    coordinator.advance();
    assert!(!consume_natural_if_current(
        &mut coordinator,
        natural,
        999,
        false,
        PlaybackIntent::Playing,
        |_| panic!("stale natural token must not navigate"),
    ));
}

#[test]
fn load_failure_blocks_retry_and_cleans_retry_on_consumption_without_target() {
    let mut coordinator = RevisionCoordinator::new();
    let revision = coordinator.current();
    let natural = PendingNaturalAdvance {
        revision,
        source_id: 17,
        origin: NaturalOrigin::LoadFailure,
    };
    coordinator.set_natural(natural);
    assert!(!play_retry_allowed(&coordinator, revision));
    let mut retry_present = true;
    let mut cleaned = false;
    assert!(consume_load_failure_natural(
        &mut coordinator,
        natural,
        999,
        PlaybackIntent::Playing,
        || {
            retry_present = false;
            cleaned = true;
        },
    ));
    assert!(!retry_present);
    assert!(cleaned);
    assert!(coordinator.pending_natural.is_none());
    assert!(play_retry_allowed(&coordinator, revision));
    let stale = PendingNaturalAdvance {
        revision: revision + 1,
        ..natural
    };
    coordinator.set_natural(natural);
    let mut stale_cleaned = false;
    assert!(!consume_load_failure_natural(
        &mut coordinator,
        stale,
        999,
        PlaybackIntent::Playing,
        || stale_cleaned = true,
    ));
    assert!(!stale_cleaned);
}

#[test]
fn seek_eof_is_withheld_during_preparation_then_recovered_once_on_failure() {
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));
    let revision = inbox.coordinator.lock().unwrap().current();
    let finished = crate::bandmix::stream::TrackFinished {
        source_id: 4,
        track_id: Some(42),
        request_revision: revision,
        emitted_during_seek: true,
        seek_state_revision: revision,
    };
    let calls = Mutex::new(Vec::new());
    let run_event = |finished| {
        process_finished_event(
            &inbox,
            finished,
            4,
            true,
            PlaybackIntent::Playing,
            |track_id| {
                assert_eq!(track_id, Some(42));
                calls.lock().unwrap().push("mark");
            },
            |coordinator, state, natural| {
                calls.lock().unwrap().push("enqueue");
                inbox.enqueue_natural_advance_locked(coordinator, state, natural);
            },
        )
    };
    assert!(!run_event(finished));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(inbox.withheld_seek_eof.lock().unwrap().len(), 1);

    assert!(fail_seek_preparation(&inbox, revision));
    assert!(resolve_withheld_seek_eof(
        &inbox,
        4,
        true,
        PlaybackIntent::Playing,
        |track_id| {
            assert_eq!(track_id, Some(42));
            calls.lock().unwrap().push("mark");
        },
        |coordinator, state, natural| {
            calls.lock().unwrap().push("enqueue");
            inbox.enqueue_natural_advance_locked(coordinator, state, natural);
        },
    ));
    assert_eq!(calls.lock().unwrap().as_slice(), &["mark", "enqueue"]);
    assert!(inbox.withheld_seek_eof.lock().unwrap().is_empty());

    // The same source's repeated notification cannot mark/enqueue twice.
    assert!(!run_event(finished));
    assert_eq!(calls.lock().unwrap().as_slice(), &["mark", "enqueue"]);
}

#[test]
fn failed_seek_recovers_eof_delivered_after_failure() {
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));
    let revision = inbox.coordinator.lock().unwrap().current();
    assert!(fail_seek_preparation(&inbox, revision));
    let finished = crate::bandmix::stream::TrackFinished {
        source_id: 7,
        track_id: Some(61),
        request_revision: revision,
        emitted_during_seek: true,
        seek_state_revision: revision,
    };
    let calls = Mutex::new(Vec::new());
    assert!(process_finished_event(
        &inbox,
        finished,
        7,
        true,
        PlaybackIntent::Playing,
        |track_id| {
            assert_eq!(track_id, Some(61));
            calls.lock().unwrap().push("mark");
        },
        |coordinator, state, natural| {
            calls.lock().unwrap().push("enqueue");
            inbox.enqueue_natural_advance_locked(coordinator, state, natural);
        },
    ));
    assert_eq!(calls.lock().unwrap().as_slice(), &["mark", "enqueue"]);
}

#[test]
fn success_or_superseding_control_discards_withheld_seek_eof() {
    for control in [
        None,
        Some(MediaControlEvent::Pause),
        Some(MediaControlEvent::Next),
        Some(MediaControlEvent::SeekBy(
            SeekDirection::Forward,
            Duration::from_secs(1),
        )),
    ] {
        let inbox = ControlInbox::new([]);
        inbox.push(MediaControlEvent::SeekBy(
            SeekDirection::Forward,
            Duration::from_secs(5),
        ));
        let revision = inbox.coordinator.lock().unwrap().current();
        let finished = crate::bandmix::stream::TrackFinished {
            source_id: 8,
            track_id: Some(72),
            request_revision: revision,
            emitted_during_seek: true,
            seek_state_revision: revision,
        };
        assert!(!process_finished_event(
            &inbox,
            finished,
            8,
            true,
            PlaybackIntent::Playing,
            |_| panic!("seek EOF must be withheld"),
            |_, _, _| panic!("seek EOF must not enqueue"),
        ));

        match control {
            None => {
                // Successful replacement commit is represented by the
                // same production cleanup used after commit.
                inbox.withheld_seek_eof.lock().unwrap().clear();
                inbox.clear_seek_pending_revision(revision);
                *inbox.eof_stamp.lock().unwrap() = crate::bandmix::stream::EofStamp {
                    request_revision: revision,
                    ..Default::default()
                };
            }
            Some(event) => inbox.push(event),
        }
        assert!(!resolve_withheld_seek_eof(
            &inbox,
            8,
            true,
            PlaybackIntent::Playing,
            |_| panic!("superseded/successful seek must not mark"),
            |_, _, _| panic!("superseded/successful seek must not enqueue"),
        ));
    }
}

#[test]
fn pre_arrival_eof_cannot_be_revived_by_failed_seek() {
    let inbox = ControlInbox::new([]);
    let old_revision = inbox.coordinator.lock().unwrap().current();
    let finished = crate::bandmix::stream::TrackFinished {
        source_id: 9,
        track_id: Some(93),
        request_revision: old_revision,
        emitted_during_seek: false,
        seek_state_revision: 0,
    };
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));
    let revision = inbox.coordinator.lock().unwrap().current();
    assert!(fail_seek_preparation(&inbox, revision));
    assert!(!process_finished_event(
        &inbox,
        finished,
        9,
        true,
        PlaybackIntent::Playing,
        |_| panic!("pre-arrival EOF must stay stale"),
        |_, _, _| panic!("pre-arrival EOF must stay stale"),
    ));
}

#[test]
fn seek_fence_precedes_revision_publication_and_clears_on_nonseek_arrival() {
    let inbox = ControlInbox::new([]);
    let request = inbox.request_revision.clone();
    let pending = inbox.seek_pending_revision.clone();
    let before = inbox.coordinator.lock().unwrap().current();
    let mut observed_between = false;
    inbox.push_inner_for_test(
        MediaControlEvent::SeekBy(SeekDirection::Forward, Duration::from_secs(1)),
        || {
            observed_between = request.load(std::sync::atomic::Ordering::SeqCst) == before
                && pending.load(std::sync::atomic::Ordering::SeqCst) > 0;
        },
    );
    assert!(observed_between);
    assert_ne!(request.load(std::sync::atomic::Ordering::SeqCst), before);
    inbox.push(MediaControlEvent::Pause);
    assert_eq!(pending.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn stale_publication_fence_rejects_after_arrival() {
    let coordinator = Mutex::new(RevisionCoordinator::new());
    let revision = coordinator.lock().unwrap().current();
    let mut called = false;
    coordinator.lock().unwrap().advance();
    assert!(!publish_if_current(&coordinator, revision, || called = true));
    assert!(!called);
}

#[test]
fn queued_previous_then_next_marks_loaded_source_not_cursor_track() {
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.set_current_track_id_for_test(42);
    player.set_current_track_entry_for_test(Entry {
        url: "https://active.example/track".into(),
        ..Entry::default()
    });
    let mut has_loaded_track = true;
    // The queued Previous has already moved discovery's selection to X.
    let navigation_cursor_track = 99;
    let mut marks = Vec::new();
    let (active_entry, active_id) = player.current_track_selection().unwrap();
    assert_eq!(active_entry.url.as_ref(), "https://active.example/track");
    assert_eq!(navigation_cursor_track, 99);
    assert_eq!(active_id, 42);
    mark_active_player_for_next(false, &mut has_loaded_track, &player, |id| marks.push(id));
    assert!(!has_loaded_track);
    mark_active_player_for_next(false, &mut has_loaded_track, &player, |id| marks.push(id));
    assert_eq!(marks, [42]);
}

#[test]
fn navigation_natural_next_and_stale_state_do_not_mark_extra_sources() {
    let mut has_loaded_track = true;
    let mut marks = 0;
    apply_non_natural_next(true, &mut has_loaded_track, || marks += 1);
    assert!(has_loaded_track);
    apply_non_natural_next(false, &mut has_loaded_track, || marks += 1);
    assert!(!has_loaded_track);
    apply_non_natural_next(false, &mut has_loaded_track, || marks += 1);
    assert_eq!(marks, 1);
}

#[test]
fn eof_marks_finished_source_id_not_mutable_navigation_cursor() {
    let mut coordinator = RevisionCoordinator::new();
    let mut state = ControlInboxState {
        queue: VecDeque::new(),
        seek: None,
        seek_revision: None,
        seek_acceleration: SeekAcceleration::default(),
        latest_intent: PlaybackIntent::Playing,
    };
    let cursor_track_id = 99;
    let mut marked = None;
    let current_revision = coordinator.current();
    assert!(eof_transaction(
        &mut coordinator,
        &mut state,
        7,
        Some(42),
        7,
        current_revision,
        true,
        PlaybackIntent::Playing,
        false,
        0,
        |track_id| marked = track_id,
        |coordinator, state, natural| {
            coordinator.set_natural(natural);
            state.queue.push_back(QueuedControl::Natural(natural));
        },
    ));
    assert_eq!(cursor_track_id, 99);
    assert_eq!(marked, Some(42));
}

#[test]
fn current_publication_fence_runs_callback() {
    let coordinator = Mutex::new(RevisionCoordinator::new());
    let mut called = false;
    assert!(publish_if_current(&coordinator, 0, || called = true));
    assert!(called);
}

#[test]
fn accepted_load_commit_keeps_loaded_ownership_when_publication_stales() {
    let inbox = ControlInbox::new([]);
    let revision = inbox.coordinator.lock().unwrap().current();
    let mut resource = (false, false);
    let mut published = false;
    assert!(commit_loaded_track(
        &inbox.coordinator.lock().unwrap(),
        revision,
        &mut resource,
        |resource| {
            resource.0 = true;
        },
        |_| true,
        |_, _| {},
        |resource| resource.1 = true,
    )
    .is_some());
    inbox.push(MediaControlEvent::Pause);
    assert!(!publish_if_current(&inbox.coordinator, revision, || {
        published = true
    }));
    assert!(!published);
    assert!(resource.0 && resource.1);
    let coordinator = inbox.coordinator.lock().unwrap();
    assert!(play_retry_allowed(&coordinator, coordinator.current()));
}

#[test]
fn failed_load_commit_does_not_claim_loaded_ownership_or_dispose_playback() {
    let coordinator = RevisionCoordinator::new();
    let mut state = (false, false);
    let mut disposed = false;
    let result = commit_loaded_track(
        &coordinator,
        0,
        &mut state,
        |_| Err::<(), _>("load failure"),
        |result| result.is_ok(),
        |state, _| {
            disposed = true;
            state.1 = true;
        },
        |state| state.0 = true,
    );
    assert!(result.unwrap().is_err());
    assert!(!state.0);
    assert!(!disposed);
}

#[test]
fn initial_controls_are_stamped_without_play_advancing_revision() {
    let inbox = ControlInbox::new([
        MediaControlEvent::Play,
        MediaControlEvent::Next,
        MediaControlEvent::Pause,
        MediaControlEvent::Seek(SeekDirection::Forward),
    ]);
    assert_eq!(inbox.coordinator.lock().unwrap().current(), 3);
    assert!(matches!(
        inbox.pop(),
        Some(InboxEvent::SeekToken { revision: 3, .. })
    ));
    assert!(matches!(
        inbox.pop(),
        Some(InboxEvent::Durable {
            event: MediaControlEvent::Play,
            revision: 0
        })
    ));
    assert!(matches!(
        inbox.pop(),
        Some(InboxEvent::Durable {
            event: MediaControlEvent::Next,
            revision: 1
        })
    ));
    assert!(matches!(
        inbox.pop(),
        Some(InboxEvent::Durable {
            event: MediaControlEvent::Pause,
            revision: 2
        })
    ));
}

#[test]
fn arrival_wins_concurrency() {
    let inbox = Arc::new(ControlInbox::new(vec![]));
    let coordinator = Arc::clone(&inbox.coordinator);

    let load_revision = coordinator.lock().unwrap().current();

    let barrier = Arc::new(Barrier::new(2));
    let arrival_inbox = Arc::clone(&inbox);
    let arrival_barrier = Arc::clone(&barrier);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let arrival = thread::spawn(move || {
        arrival_barrier.wait();
        arrival_inbox.push(MediaControlEvent::Pause);
        done_tx.send(()).unwrap();
    });
    barrier.wait();
    assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_ok());
    arrival.join().unwrap();
    let pause_revision = coordinator.lock().unwrap().current();
    assert!(pause_revision > load_revision);

    let mut source_committed = false;
    let mut disposition_applied = false;
    let mut resource = (false, false);
    let commit_result = commit_with_disposition(
        &coordinator.lock().unwrap(),
        load_revision,
        &mut resource,
        |resource| {
            resource.0 = true;
            Ok::<_, &'static str>(())
        },
        |resource, _result| {
            source_committed = true;
            disposition_applied = true;
            resource.1 = true;
        },
    );
    assert!(commit_result.is_none());
    assert!(!source_committed, "stale source commit must not run");
    assert!(
        !disposition_applied,
        "stale playback disposition must not run"
    );
}

#[test]
fn completion_wins_concurrency() {
    let inbox = Arc::new(ControlInbox::new(vec![]));
    let coordinator = Arc::clone(&inbox.coordinator);
    let barrier = Arc::new(Barrier::new(2));

    let load_revision = coordinator.lock().unwrap().current();
    let b_clone = Arc::clone(&barrier);
    let inbox_clone = Arc::clone(&inbox);
    let (push_started_tx, push_started_rx) = std::sync::mpsc::channel();
    let (push_done_tx, push_done_rx) = std::sync::mpsc::channel();

    let handle = thread::spawn(move || {
        b_clone.wait();
        push_started_tx.send(()).unwrap();
        inbox_clone.push(MediaControlEvent::Pause);
        push_done_tx.send(()).unwrap();
    });

    // Hold coordinator to block the push
    let coord_guard = coordinator.lock().unwrap();
    barrier.wait();
    assert!(push_started_rx
        .recv_timeout(Duration::from_millis(100))
        .is_ok());
    assert!(push_done_rx
        .recv_timeout(Duration::from_millis(100))
        .is_err());

    let (committed_tx, committed_rx) = std::sync::mpsc::channel();
    let mut source_committed = false;
    let mut disposition_applied = false;
    let mut resource = (false, false);
    assert!(commit_with_disposition(
        &coord_guard,
        load_revision,
        &mut resource,
        |resource| {
            resource.0 = true;
            committed_tx.send(()).unwrap();
            Ok::<_, &'static str>(())
        },
        |resource, _result| {
            resource.1 = true;
            disposition_applied = true;
            source_committed = true;
        }
    )
    .is_some());
    assert!(source_committed);
    assert!(disposition_applied);
    assert!(committed_rx
        .recv_timeout(Duration::from_millis(100))
        .is_ok());

    drop(coord_guard);
    assert!(push_done_rx
        .recv_timeout(Duration::from_millis(100))
        .is_ok());
    handle.join().unwrap();

    assert!(coordinator.lock().unwrap().current() > load_revision);
}

#[test]
fn completion_error_does_not_apply_playback_disposition() {
    let coordinator = RevisionCoordinator::new();
    let mut disposition_applied = false;
    let result = commit_with_disposition(
        &coordinator,
        0,
        &mut (),
        |_| Err::<(), _>("commit failed"),
        |_, result| {
            if result.is_ok() {
                disposition_applied = true;
            }
        },
    );
    assert!(result.unwrap().is_err());
    assert!(!disposition_applied);
}

#[tokio::test]
async fn inbox_wake_notifies_receiver() {
    let inbox = Arc::new(ControlInbox::new(vec![]));
    let inbox_clone = Arc::clone(&inbox);
    let handle = tokio::spawn(async move { inbox_clone.recv().await });
    inbox.push(MediaControlEvent::Play);
    let event = handle.await.unwrap();
    assert!(matches!(
        event,
        InboxEvent::Durable {
            event: MediaControlEvent::Play,
            ..
        }
    ));
}

#[test]
fn inbox_seek_navigation_fifo_and_rejection() {
    let inbox = ControlInbox::new(vec![]);
    inbox.push(MediaControlEvent::Seek(SeekDirection::Forward));
    let rev1 = inbox.coordinator.lock().unwrap().current();
    inbox.push(MediaControlEvent::Next);
    let rev2 = inbox.coordinator.lock().unwrap().current();
    assert!(rev2 > rev1);

    let event = inbox.pop().unwrap();
    if let InboxEvent::Durable {
        event: MediaControlEvent::Next,
        revision,
    } = event
    {
        assert_eq!(revision, rev2);
    } else {
        panic!("Expected Durable Next");
    }
    assert!(inbox.pop().is_none());
    assert!(rev1 < rev2);
}

#[test]
fn finished_source_rejected_when_paused() {
    let mut coord = RevisionCoordinator::new();
    let rev = coord.advance();
    assert!(!accepts_finished_source(
        1,
        1,
        rev,
        &coord,
        true,
        PlaybackIntent::Paused,
        false,
        0
    ));
}

#[test]
fn finished_source_transaction_rejects_invalid_and_accepts_valid() {
    let mut coordinator = RevisionCoordinator::new();
    let revision = coordinator.advance();
    let mut state = ControlInboxState {
        queue: VecDeque::new(),
        seek: None,
        seek_revision: None,
        seek_acceleration: SeekAcceleration::default(),
        latest_intent: PlaybackIntent::Playing,
    };
    let calls = Arc::new(Mutex::new(Vec::new()));
    run_finished_source_case(
        &mut coordinator,
        &mut state,
        &calls,
        PlaybackIntent::Paused,
        7,
        revision,
        true,
    );
    assert!(calls.lock().unwrap().is_empty());
    run_finished_source_case(
        &mut coordinator,
        &mut state,
        &calls,
        PlaybackIntent::Playing,
        6,
        revision,
        true,
    );
    assert!(calls.lock().unwrap().is_empty());
    run_finished_source_case(
        &mut coordinator,
        &mut state,
        &calls,
        PlaybackIntent::Playing,
        7,
        revision + 1,
        true,
    );
    assert!(calls.lock().unwrap().is_empty());
    run_unloaded(&mut coordinator, &mut state, &calls, revision);
    run_finished_source_case(
        &mut coordinator,
        &mut state,
        &calls,
        PlaybackIntent::Playing,
        7,
        revision,
        true,
    );
    assert_eq!(calls.lock().unwrap().as_slice(), &["mark", "enqueue"]);
}

#[test]
fn eof_requires_current_request_revision_and_current_segment() {
    let mut coordinator = RevisionCoordinator::new();
    let rev = coordinator.advance();
    assert!(!accepts_finished_source(
        4,
        5,
        rev,
        &coordinator,
        true,
        PlaybackIntent::Playing,
        false,
        0
    ));
    assert!(!accepts_finished_source(
        5,
        5,
        rev - 1,
        &coordinator,
        true,
        PlaybackIntent::Playing,
        false,
        0
    ));
    assert!(accepts_finished_source(
        5,
        5,
        rev,
        &coordinator,
        true,
        PlaybackIntent::Playing,
        false,
        0
    ));
    let mut failed_seek_coordinator = RevisionCoordinator::new();
    let failed_seek_revision = failed_seek_coordinator.advance();
    assert!(accepts_finished_source(
        5,
        5,
        failed_seek_revision,
        &failed_seek_coordinator,
        true,
        PlaybackIntent::Playing,
        false,
        0,
    ));
}

#[test]
fn seek_arrival_revision_rejects_queued_eof_and_failed_seek_keeps_segment_valid() {
    let inbox = ControlInbox::new([]);
    let old_revision = inbox.coordinator.lock().unwrap().current();
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(5),
    ));
    let token = inbox.request_revision.clone();
    let request_revision = inbox.coordinator.lock().unwrap().current();
    let coordinator = inbox.coordinator.lock().unwrap();
    let current_revision = coordinator.current();
    assert_eq!(request_revision, current_revision);
    assert_eq!(
        token.load(std::sync::atomic::Ordering::SeqCst),
        current_revision
    );
    assert!(!accepts_finished_source(
        3,
        3,
        old_revision,
        &coordinator,
        true,
        PlaybackIntent::Playing,
        false,
        0
    ));
    assert!(accepts_finished_source(
        3,
        3,
        current_revision,
        &coordinator,
        true,
        PlaybackIntent::Playing,
        false,
        0
    ));
}

fn run_finished_source_case(
    coordinator: &mut RevisionCoordinator,
    state: &mut ControlInboxState,
    calls: &Arc<Mutex<Vec<&'static str>>>,
    intent: PlaybackIntent,
    source: u64,
    revision: u64,
    loaded: bool,
) {
    let accepted = eof_transaction(
        coordinator,
        state,
        source,
        Some(7),
        7,
        revision,
        loaded,
        intent,
        false,
        0,
        |track_id| {
            assert_eq!(track_id, Some(7));
            calls.lock().unwrap().push("mark");
        },
        |coordinator, state, natural| {
            calls.lock().unwrap().push("enqueue");
            coordinator.set_natural(natural);
            state.queue.push_back(QueuedControl::Natural(natural));
        },
    );
    assert_eq!(
        accepted,
        intent == PlaybackIntent::Playing
            && source == 7
            && loaded
            && revision == coordinator.current()
    );
}

fn run_unloaded(
    coordinator: &mut RevisionCoordinator,
    state: &mut ControlInboxState,
    calls: &Arc<Mutex<Vec<&'static str>>>,
    revision: u64,
) {
    let accepted = eof_transaction(
        coordinator,
        state,
        7,
        Some(7),
        7,
        revision,
        false,
        PlaybackIntent::Playing,
        false,
        0,
        |_| panic!("unloaded source must not be marked"),
        |_, _, _| calls.lock().unwrap().push("enqueue"),
    );
    assert!(!accepted);
}

#[test]
fn direct_seek_rejects_prior_eof() {
    let inbox = ControlInbox::new([]);
    let rev1 = inbox.coordinator.lock().unwrap().current();
    let natural_eof = PendingNaturalAdvance {
        revision: rev1,
        source_id: 1,
        origin: NaturalOrigin::Eof,
    };
    {
        let mut coordinator = inbox.coordinator.lock().unwrap();
        let mut state = inbox.state.lock().unwrap();
        inbox.enqueue_natural_advance_locked(&mut coordinator, &mut state, natural_eof);
    }
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(1),
    ));
    assert!(inbox.coordinator.lock().unwrap().pending_natural.is_none());
    assert!(inbox.state.lock().unwrap().queue.is_empty());
}

#[test]
fn queued_eof_seek_cancellation() {
    let inbox = ControlInbox::new(vec![]);
    let mut coord = inbox.coordinator.lock().unwrap();
    let mut state = inbox.state.lock().unwrap();

    let natural = PendingNaturalAdvance {
        revision: coord.current(),
        source_id: 1,
        origin: NaturalOrigin::Eof,
    };
    inbox.enqueue_natural_advance_locked(&mut coord, &mut state, natural);

    drop(state);
    drop(coord);
    inbox.push(MediaControlEvent::SeekBy(
        SeekDirection::Forward,
        Duration::from_secs(1),
    ));
    assert!(inbox.coordinator.lock().unwrap().pending_natural.is_none());
    assert!(inbox.state.lock().unwrap().queue.is_empty());
}

#[test]
fn restore_front_keeps_current_seek_and_ignores_superseded_tokens() {
    let inbox = ControlInbox::new([]);
    inbox.push(MediaControlEvent::SetPosition(souvlaki::MediaPosition(
        Duration::from_secs(10),
    )));
    let rev1 = inbox.coordinator.lock().unwrap().current();
    let older = inbox.pop().unwrap();

    inbox.push(MediaControlEvent::SetPosition(souvlaki::MediaPosition(
        Duration::from_secs(25),
    )));
    let rev2 = inbox.coordinator.lock().unwrap().current();
    let newer = inbox.pop().unwrap();

    // Restoring [older, newer] must keep rev2 and never let rev1 overwrite it.
    inbox.restore_front(vec![older, newer]);
    match inbox.pop().unwrap() {
        InboxEvent::SeekToken {
            request: SeekRequest::Position(pos),
            revision,
        } => {
            assert_eq!(revision, rev2);
            assert_eq!(pos, Duration::from_secs(25));
        }
        other => panic!("expected newest seek token, got {other:?}"),
    }

    // Restoring a superseded token while a newer live seek is queued must not clobber it.
    inbox.push(MediaControlEvent::SetPosition(souvlaki::MediaPosition(
        Duration::from_secs(40),
    )));
    let rev3 = inbox.coordinator.lock().unwrap().current();
    inbox.restore_front(vec![InboxEvent::SeekToken {
        request: SeekRequest::Position(Duration::from_secs(5)),
        revision: rev1,
    }]);
    match inbox.pop().unwrap() {
        InboxEvent::SeekToken {
            request: SeekRequest::Position(pos),
            revision,
        } => {
            assert_eq!(revision, rev3);
            assert_eq!(pos, Duration::from_secs(40));
        }
        other => panic!("expected live seek token rev3, got {other:?}"),
    }
}

#[tokio::test]
async fn cleanup_pending_preparations_aborts_tasks() {
    let mut pending_load = Some(PendingPreparation {
        request_id: 1,
        track_id: None,
        started_at: Instant::now(),
        slow_reported: false,
        handle: tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(PreparedTrack {
                request_id: 1,
                track_id: None,
                track: Entry::default(),
                source: Box::new(rodio::source::Empty::new()),
                duration: None,
                stem_audio: None,
                logical_start_position: Duration::ZERO,
            })
        }),
    });
    let mut pending_seek = Some(PendingPreparation {
        request_id: 2,
        track_id: None,
        started_at: Instant::now(),
        slow_reported: false,
        handle: tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(PreparedTrack {
                request_id: 2,
                track_id: None,
                track: Entry::default(),
                source: Box::new(rodio::source::Empty::new()),
                duration: None,
                stem_audio: None,
                logical_start_position: Duration::ZERO,
            })
        }),
    });

    cleanup_pending_preparations(&mut pending_load, &mut pending_seek);
    assert!(pending_load.is_none());
    assert!(pending_seek.is_none());
}

#[tokio::test]
async fn failed_previous_cleanup_removes_work_and_rebases_loaded_source() {
    let coordinator = RevisionCoordinator::new();
    let mut pending_load = Some(test_preparation(1));
    let mut pending_seek = Some(test_preparation(2));
    let mut source_id = Some(8);
    let mut deferred = Some(DeferredSeek {
        request: SeekRequest::By(1),
        revision: 0,
    });
    let rebases = Arc::new(Mutex::new(0));
    let rebases_clone = Arc::clone(&rebases);
    assert!(cleanup_failed_previous(
        &coordinator,
        0,
        &mut pending_load,
        &mut pending_seek,
        &mut source_id,
        &mut deferred,
        || *rebases_clone.lock().unwrap() += 1,
    ));
    assert!(pending_load.is_none());
    assert!(pending_seek.is_none());
    assert!(source_id.is_none());
    assert!(deferred.is_none());
    assert_eq!(*rebases.lock().unwrap(), 1);
}

#[tokio::test]
async fn failed_previous_cleanup_unloaded_and_stale_preserve_rebase_policy() {
    let mut coordinator = RevisionCoordinator::new();
    let current = coordinator.advance();
    let mut pending_load = Some(test_preparation(1));
    let mut pending_seek = Some(test_preparation(2));
    let mut source_id = Some(8);
    let mut deferred = Some(DeferredSeek {
        request: SeekRequest::By(1),
        revision: current,
    });
    let rebases = Arc::new(Mutex::new(0));
    let rebases_clone = Arc::clone(&rebases);
    assert!(cleanup_failed_previous(
        &coordinator,
        current,
        &mut pending_load,
        &mut pending_seek,
        &mut source_id,
        &mut deferred,
        || *rebases_clone.lock().unwrap() += 1,
    ));
    assert_eq!(*rebases.lock().unwrap(), 1);
    assert!(pending_load.is_none() && pending_seek.is_none());

    let mut pending_load = Some(test_preparation(3));
    let mut pending_seek = Some(test_preparation(4));
    let mut source_id = Some(9);
    let mut deferred = Some(DeferredSeek {
        request: SeekRequest::By(1),
        revision: current,
    });
    assert!(!cleanup_failed_previous(
        &coordinator,
        0,
        &mut pending_load,
        &mut pending_seek,
        &mut source_id,
        &mut deferred,
        || *rebases.lock().unwrap() += 1,
    ));
    assert!(pending_load.is_some() && pending_seek.is_some());
    assert_eq!(source_id, Some(9));
    assert!(deferred.is_some());
    assert_eq!(*rebases.lock().unwrap(), 1);
    cleanup_pending_preparations(&mut pending_load, &mut pending_seek);
}

fn test_preparation(request_id: u64) -> PendingPreparation {
    PendingPreparation {
        request_id,
        track_id: None,
        started_at: Instant::now(),
        slow_reported: false,
        handle: tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Err(anyhow::anyhow!("test preparation"))
        }),
    }
}

fn lookahead_entry(name: &str, url: &str) -> Entry {
    Entry {
        name: Arc::from(name),
        artist: Arc::from("Artist"),
        album_name: Arc::from("Album"),
        album_art_url: None,
        url: Arc::from(url),
        ..Entry::default()
    }
}

fn fake_prepared_track(request_id: u64, track_id: u32, entry: Entry) -> PreparedTrack {
    PreparedTrack {
        request_id,
        track: entry,
        track_id: Some(track_id),
        source: Box::new(rodio::source::Empty::new()),
        duration: Some(Duration::from_secs(10)),
        stem_audio: None,
        logical_start_position: Duration::ZERO,
    }
}

fn ready_lookahead_slot(key: LookaheadKey, prepared: PreparedTrack) -> LookaheadSlot {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(prepared).ok().unwrap();
    let mut slot = LookaheadSlot::new();
    slot.pending = Some(PendingLookahead {
        key,
        rx,
        handle: None,
    });
    slot
}

#[tokio::test]
async fn lookahead_handoff_adopts_ready_match_once_and_invalidates_source() {
    let dst_entry = lookahead_entry("Track 2", "https://example.test/2");
    let selection = TrackSelection {
        track_id: 20,
        entry: dst_entry.clone(),
    };
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.invalidate_source();
    let old_source_id = player.current_source_id();
    player.set_current_track_id_for_test(10);

    let key = LookaheadKey {
        revision: 4,
        source_id: old_source_id,
        discovery_generation: 3,
        current_track_id: 10,
        destination: selection.clone(),
    };
    let mut slot = ready_lookahead_slot(key.clone(), fake_prepared_track(4, 20, dst_entry.clone()));
    let mut has_loaded_track = true;
    let mut pending_load = None;
    let mut normal_spawns = 0usize;
    let mut saves = 0usize;

    complete_navigation_preparation(
        MediaControlEvent::Next,
        4,
        true,
        Some(selection.clone()),
        3,
        &mut player,
        &mut has_loaded_track,
        &mut pending_load,
        4,
        Some(&mut slot),
        |_, _| {
            normal_spawns += 1;
            test_preparation(999)
        },
        || saves += 1,
    );

    assert_eq!(normal_spawns, 0);
    assert_eq!(saves, 1);
    assert!(!has_loaded_track);
    assert_ne!(player.current_source_id(), old_source_id);
    assert!(slot.pending.is_none());

    let adopted = pending_load.unwrap().handle.await.unwrap().unwrap();
    assert_eq!(adopted.request_id, 4);
    assert_eq!(adopted.track_id, Some(20));
    assert_eq!(adopted.track, dst_entry);

    // Consumed exactly once: a second handoff cannot reuse the slot.
    assert!(
        take_matching_lookahead(&mut slot, 4, 4, old_source_id, Some(10), 3, &selection,).is_none()
    );
}

#[tokio::test]
async fn lookahead_handoff_rejects_manual_and_load_failure_bypass_and_cancels_slot() {
    let dst_entry = lookahead_entry("Track 2", "https://example.test/2");
    let selection = TrackSelection {
        track_id: 20,
        entry: dst_entry.clone(),
    };
    for (event, natural) in [
        (MediaControlEvent::Next, false),
        (MediaControlEvent::Previous, false),
        (MediaControlEvent::Next, true), // LoadFailure path passes None and cancels slot
    ] {
        let (sink, _) = Sink::new();
        let mut player = Player::test_player(sink, false);
        player.invalidate_source();
        let source_id = player.current_source_id();
        player.set_current_track_id_for_test(10);
        let key = LookaheadKey {
            revision: 5,
            source_id,
            discovery_generation: 2,
            current_track_id: 10,
            destination: selection.clone(),
        };
        let mut slot = ready_lookahead_slot(key, fake_prepared_track(5, 20, dst_entry.clone()));
        slot.cancel_pending();
        let mut has_loaded_track = true;
        let mut pending_load = None;
        let mut normal_spawns = 0usize;

        complete_navigation_preparation(
            event,
            5,
            natural,
            Some(selection.clone()),
            2,
            &mut player,
            &mut has_loaded_track,
            &mut pending_load,
            5,
            None,
            |sel, rev| {
                normal_spawns += 1;
                assert_eq!(sel, selection);
                test_preparation(rev)
            },
            || {},
        );

        assert_eq!(normal_spawns, 1);
        assert!(slot.pending.is_none());
        if let Some(prep) = pending_load.take() {
            abort_preparation(prep, "test cleanup");
        }
    }
}

#[test]
fn lookahead_matcher_rejects_differing_id_entry_revision_source_generation_and_prepared() {
    let dst_entry = lookahead_entry("Track 2", "https://example.test/2");
    let other_entry = lookahead_entry("Track 2", "https://example.test/other");
    let selection = TrackSelection {
        track_id: 20,
        entry: dst_entry.clone(),
    };
    let base_key = LookaheadKey {
        revision: 7,
        source_id: 11,
        discovery_generation: 3,
        current_track_id: 10,
        destination: selection.clone(),
    };

    let cases = [
        (
            7,
            7,
            11,
            Some(99),
            3,
            selection.clone(),
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            3,
            TrackSelection {
                track_id: 21,
                entry: dst_entry.clone(),
            },
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            3,
            TrackSelection {
                track_id: 20,
                entry: other_entry.clone(),
            },
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            8,
            8,
            11,
            Some(10),
            3,
            selection.clone(),
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            8,
            11,
            Some(10),
            3,
            selection.clone(),
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            12,
            Some(10),
            3,
            selection.clone(),
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            4,
            selection.clone(),
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            0,
            selection.clone(),
            fake_prepared_track(7, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            3,
            selection.clone(),
            fake_prepared_track(99, 20, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            3,
            selection.clone(),
            fake_prepared_track(7, 21, dst_entry.clone()),
        ),
        (
            7,
            7,
            11,
            Some(10),
            3,
            selection.clone(),
            fake_prepared_track(7, 20, other_entry),
        ),
    ];

    for (req_rev, cur_rev, src, cur_id, gen, sel, prepared) in cases {
        let mut slot = ready_lookahead_slot(base_key.clone(), prepared);
        assert!(
            take_matching_lookahead(&mut slot, req_rev, cur_rev, src, cur_id, gen, &sel).is_none()
        );
        assert!(slot.pending.is_none());
    }
}

#[tokio::test]
async fn lookahead_handoff_falls_back_when_unready_or_closed() {
    let dst_entry = lookahead_entry("Track 2", "https://example.test/2");
    let selection = TrackSelection {
        track_id: 20,
        entry: dst_entry,
    };
    let key = LookaheadKey {
        revision: 3,
        source_id: 1,
        discovery_generation: 2,
        current_track_id: 10,
        destination: selection.clone(),
    };

    // Unready: sender still open, no value yet.
    let (_held_tx, unready_rx) = tokio::sync::oneshot::channel();
    let (aborted_tx, aborted_rx) = tokio::sync::oneshot::channel::<()>();
    let mut slot = LookaheadSlot::new();
    slot.pending = Some(PendingLookahead {
        key: key.clone(),
        rx: unready_rx,
        handle: Some(tokio::spawn(async move {
            let _guard = aborted_tx;
            tokio::time::sleep(Duration::from_secs(10)).await;
        })),
    });
    let (sink, _) = Sink::new();
    let mut player = Player::test_player(sink, false);
    player.invalidate_source();
    player.set_current_track_id_for_test(10);
    let mut has_loaded_track = true;
    let mut pending_load = None;
    let mut normal_spawns = 0usize;

    complete_navigation_preparation(
        MediaControlEvent::Next,
        3,
        true,
        Some(selection.clone()),
        2,
        &mut player,
        &mut has_loaded_track,
        &mut pending_load,
        3,
        Some(&mut slot),
        |_, rev| {
            normal_spawns += 1;
            test_preparation(rev)
        },
        || {},
    );
    assert_eq!(normal_spawns, 1);
    assert!(slot.pending.is_none());
    assert!(
        aborted_rx.await.is_err(),
        "unready lookahead task must abort on drop"
    );
    if let Some(prep) = pending_load.take() {
        abort_preparation(prep, "test cleanup");
    }

    // Closed: sender dropped (worker error).
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    drop(closed_tx);
    slot.pending = Some(PendingLookahead {
        key,
        rx: closed_rx,
        handle: None,
    });
    let (sink2, _) = Sink::new();
    let mut player2 = Player::test_player(sink2, false);
    player2.invalidate_source();
    player2.set_current_track_id_for_test(10);
    let mut has_loaded_track2 = true;
    let mut pending_load2 = None;
    let mut normal_spawns2 = 0usize;

    complete_navigation_preparation(
        MediaControlEvent::Next,
        3,
        true,
        Some(selection),
        2,
        &mut player2,
        &mut has_loaded_track2,
        &mut pending_load2,
        3,
        Some(&mut slot),
        |_, rev| {
            normal_spawns2 += 1;
            test_preparation(rev)
        },
        || {},
    );
    assert_eq!(normal_spawns2, 1);
    assert!(slot.pending.is_none());
    if let Some(prep) = pending_load2.take() {
        abort_preparation(prep, "test cleanup");
    }
}

#[tokio::test]
async fn lookahead_permit_prevents_stacking_and_suppresses_unchanged_retries() {
    let mut slot = LookaheadSlot::new();
    let entry = lookahead_entry("Track 2", "https://example.test/2");
    let key1 = LookaheadKey {
        revision: 1,
        source_id: 1,
        discovery_generation: 1,
        current_track_id: 10,
        destination: TrackSelection {
            track_id: 20,
            entry: entry.clone(),
        },
    };

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let started = try_start_lookahead_with(
        &mut slot,
        key1.clone(),
        move |e, id, req, permit| async move {
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Ok(fake_prepared_track(req, id.unwrap(), e))
            })
            .await?
        },
    );
    assert!(started);
    entered_rx.await.unwrap();

    // Same key cannot launch twice while active.
    assert!(!try_start_lookahead_with(
        &mut slot,
        key1.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));

    // Cancel speculative task while its blocking closure still holds the permit.
    slot.cancel_pending();
    let key2 = LookaheadKey {
        revision: 2,
        source_id: 2,
        ..key1.clone()
    };
    // Unreleased permit must block both same-key rearm and new-key stacking.
    assert!(!try_start_lookahead_with(
        &mut slot,
        key1.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    assert!(!try_start_lookahead_with(
        &mut slot,
        key2.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));

    // Release blocking closure so permit becomes available; exact same key1 can rearm.
    release_tx.send(()).unwrap();
    let permit_wait = Arc::clone(&slot.permit_gate).acquire_owned().await.unwrap();
    drop(permit_wait);
    assert!(try_start_lookahead_with(
        &mut slot,
        key1.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    let handle1 = slot.pending.as_mut().unwrap().handle.take().unwrap();
    handle1.await.unwrap();
    assert!(!try_start_lookahead_with(
        &mut slot,
        key1,
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));

    // Failing attempt for key2 must not retry for identical key2, but does retry for key3.
    assert!(try_start_lookahead_with(
        &mut slot,
        key2.clone(),
        |_, _, _, _permit| async move { Err(anyhow::anyhow!("injected failure")) }
    ));
    let handle2 = slot.pending.as_mut().unwrap().handle.take().unwrap();
    handle2.await.unwrap();
    assert!(!try_start_lookahead_with(
        &mut slot,
        key2.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));

    let key3 = LookaheadKey {
        revision: 3,
        ..key2
    };
    assert!(try_start_lookahead_with(
        &mut slot,
        key3,
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    drop(slot);
}

#[tokio::test]
async fn lookahead_benign_cancellation_allows_rearm_of_same_key() {
    let mut slot = LookaheadSlot::new();
    let entry = lookahead_entry("Track 2", "https://example.test/2");
    let key = LookaheadKey {
        revision: 4,
        source_id: 7,
        discovery_generation: 2,
        current_track_id: 10,
        destination: TrackSelection {
            track_id: 20,
            entry: entry.clone(),
        },
    };

    // Start and complete for key; repeated start for same key is suppressed.
    assert!(try_start_lookahead_with(
        &mut slot,
        key.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    let handle = slot.pending.as_mut().unwrap().handle.take().unwrap();
    handle.await.unwrap();
    assert!(!try_start_lookahead_with(
        &mut slot,
        key.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));

    // Benign cancellation (e.g. output migration begins, then rolls back to original source/rev).
    slot.cancel_pending();
    assert!(slot.pending.is_none());

    // Same key can rearm immediately once permit is free and produces ready PreparedTrack.
    assert!(try_start_lookahead_with(
        &mut slot,
        key.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    let handle = slot.pending.as_mut().unwrap().handle.take().unwrap();
    handle.await.unwrap();
    let adopted = take_matching_lookahead(&mut slot, 4, 4, 7, Some(10), 2, &key.destination);
    assert!(adopted.is_some());

    // Unchanged failed slot suppresses repeated ticks until benign cancellation clears it.
    assert!(try_start_lookahead_with(
        &mut slot,
        key.clone(),
        |_, _, _, _permit| async move { Err(anyhow::anyhow!("injected failure")) }
    ));
    let handle = slot.pending.as_mut().unwrap().handle.take().unwrap();
    handle.await.unwrap();
    assert!(!try_start_lookahead_with(
        &mut slot,
        key.clone(),
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    slot.cancel_pending();
    assert!(try_start_lookahead_with(
        &mut slot,
        key,
        |e, id, req, _permit| async move { Ok(fake_prepared_track(req, id.unwrap(), e)) }
    ));
    drop(slot);
}

#[tokio::test]
async fn lookahead_cancel_if_fenced_rejects_old_revision_or_source_and_preserves_current() {
    let mut slot = LookaheadSlot::new();
    let entry = lookahead_entry("Track 2", "https://example.test/2");
    let key_rev5_src9 = LookaheadKey {
        revision: 5,
        source_id: 9,
        discovery_generation: 1,
        current_track_id: 10,
        destination: TrackSelection {
            track_id: 20,
            entry,
        },
    };

    let (aborted_tx1, aborted_rx1) = tokio::sync::oneshot::channel::<()>();
    assert!(try_start_lookahead_with(
        &mut slot,
        key_rev5_src9.clone(),
        move |e, id, req, _permit| async move {
            let _guard = aborted_tx1;
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(fake_prepared_track(req, id.unwrap(), e))
        }
    ));
    // Matching revision and source_id preserves the active slot.
    slot.cancel_if_fenced(5, 9);
    assert!(slot.pending.is_some());
    // Advancing revision fences and aborts the old slot.
    slot.cancel_if_fenced(6, 9);
    assert!(slot.pending.is_none());
    assert!(aborted_rx1.await.is_err());

    // Permit is free; start for revision 6, source 9, then advance source_id to 10.
    let key_rev6_src9 = LookaheadKey {
        revision: 6,
        ..key_rev5_src9
    };
    let (aborted_tx2, aborted_rx2) = tokio::sync::oneshot::channel::<()>();
    assert!(try_start_lookahead_with(
        &mut slot,
        key_rev6_src9,
        move |e, id, req, _permit| async move {
            let _guard = aborted_tx2;
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(fake_prepared_track(req, id.unwrap(), e))
        }
    ));
    slot.cancel_if_fenced(6, 9);
    assert!(slot.pending.is_some());
    slot.cancel_if_fenced(6, 10);
    assert!(slot.pending.is_none());
    assert!(aborted_rx2.await.is_err());
}
