use rodio::{
    cpal::traits::{DeviceTrait, HostTrait},
    mixer::Mixer,
    DeviceSinkBuilder, MixerDeviceSink,
};
#[cfg(test)]
use std::num::NonZero;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info, warn};

const TOPOLOGY_POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioOutputStatus {
    Stable,
    Reconfiguring,
    DegradedFallback,
    Failed(String),
}

#[derive(Clone)]
struct Request {
    generation: u64,
    desired: Option<String>,
    topology_change: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeviceConfigSignature {
    name: String,
    sample_rate: u32,
    channels: u16,
    sample_format: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedDeviceSignature {
    match_count: usize,
    config: Option<DeviceConfigSignature>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TopologySignature {
    default_output: Option<DeviceConfigSignature>,
    selected: Option<SelectedDeviceSignature>,
}

impl TopologySignature {
    fn unchanged() -> Self {
        Self {
            default_output: None,
            selected: None,
        }
    }
}

trait LeaseResource: Send + Sync {}
impl<T: Send + Sync> LeaseResource for T {}

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct StreamHealth(Arc<StreamHealthInner>);

struct StreamHealthInner {
    id: u64,
    error: Mutex<Option<String>>,
}

impl StreamHealth {
    fn new() -> Self {
        let id = NEXT_STREAM_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("audio stream identity exhausted");
        Self(Arc::new(StreamHealthInner {
            id,
            error: Mutex::new(None),
        }))
    }

    fn id(&self) -> u64 {
        self.0.id
    }

    /// Callback invalidation and guarded acceptance serialize on this mutex.
    /// Whichever acquires it first is the linearization point.
    fn invalidate(&self, message: String) -> bool {
        let mut error = self.0.error.lock().unwrap();
        if error.is_some() {
            return false;
        }
        *error = Some(message);
        true
    }
}

fn report_stream_health_error(
    errors: &mpsc::UnboundedSender<ErrorEvent>,
    health: StreamHealth,
    message: String,
) -> bool {
    if !health.invalidate(message.clone()) {
        return false;
    }
    errors
        .send(ErrorEvent {
            health,
            message,
            ack: None,
        })
        .is_ok()
}

struct ErrorEvent {
    health: StreamHealth,
    message: String,
    ack: Option<oneshot::Sender<()>>,
}

/// Cloneable retention token. The inner mutex makes the stream lease Send+Sync
/// without assuming those properties on Rodio's backend stream itself.
#[derive(Clone)]
pub struct StreamLease(#[allow(dead_code)] Arc<dyn LeaseResource>);

impl StreamLease {
    fn new(stream: MixerDeviceSink) -> Self {
        Self(Arc::new(Mutex::new(stream)))
    }

    #[cfg(test)]
    pub(crate) fn fake() -> Self {
        Self(Arc::new(()))
    }

    #[cfg(test)]
    pub(crate) fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

#[derive(Clone)]
pub struct OutputCandidate {
    pub generation: u64,
    pub desired_device: Option<String>,
    pub resolved_device: String,
    pub status: AudioOutputStatus,
    pub mixer: Mixer,
    #[allow(dead_code)] // Held to keep the underlying audio stream alive until retired.
    pub lease: StreamLease,
    health: StreamHealth,
}

#[cfg(test)]
impl OutputCandidate {
    pub(crate) fn test_candidate() -> Self {
        Self {
            generation: 1,
            desired_device: None,
            resolved_device: "test".into(),
            status: AudioOutputStatus::Stable,
            mixer: rodio::mixer::mixer(NonZero::new(2).unwrap(), NonZero::new(44_100).unwrap()).0,
            lease: StreamLease::fake(),
            health: StreamHealth::new(),
        }
    }

    pub(crate) fn test_mark_unhealthy(&self) {
        self.health.invalidate("test candidate failure".into());
    }

    pub(crate) fn test_is_healthy(&self) -> bool {
        self.health.0.error.lock().unwrap().is_none()
    }
}

#[derive(Clone)]
enum CandidateState {
    Pending,
    Ready(OutputCandidate),
    Failed(AudioOutputStatus),
}

struct State {
    request_generation: u64,
    active_generation: u64,
    desired: Option<String>,
    topology_change: bool,
    #[cfg(test)]
    snapshot_revision: u64,
    active: Option<OutputCandidate>,
    candidate: CandidateState,
    status: AudioOutputStatus,
    recovery_attempted: bool,
    topology_signature: Option<TopologySignature>,
}

impl State {
    fn new() -> Self {
        Self {
            request_generation: 0,
            active_generation: 0,
            desired: None,
            topology_change: false,
            #[cfg(test)]
            snapshot_revision: 0,
            active: None,
            candidate: CandidateState::Pending,
            status: AudioOutputStatus::Reconfiguring,
            recovery_attempted: false,
            topology_signature: None,
        }
    }

    fn snapshot(&self) -> AudioSnapshot {
        AudioSnapshot {
            #[cfg(test)]
            revision: self.snapshot_revision,
            request_generation: self.request_generation,
            active_generation: self.active_generation,
            desired_device: self.desired.clone(),
            status: self.status.clone(),
            active: self.active.clone(),
            candidate: match &self.candidate {
                CandidateState::Ready(candidate) => Some(candidate.clone()),
                CandidateState::Pending | CandidateState::Failed(_) => None,
            },
            candidate_status: match &self.candidate {
                CandidateState::Pending => Some(AudioOutputStatus::Reconfiguring),
                CandidateState::Ready(candidate) => Some(candidate.status.clone()),
                CandidateState::Failed(status) => Some(status.clone()),
            },
        }
    }

    /// Publish while holding the state gate so concurrent publications cannot
    /// overtake each other. The caller must keep the returned snapshot alive
    /// until after releasing the gate because it may retain a stream lease.
    fn publish(&mut self, snapshots: &watch::Sender<AudioSnapshot>) -> AudioSnapshot {
        #[cfg(test)]
        {
            self.snapshot_revision = self
                .snapshot_revision
                .checked_add(1)
                .expect("audio snapshot revision exhausted");
        }
        snapshots.send_replace(self.snapshot())
    }
}

#[derive(Clone)]
pub struct AudioSnapshot {
    #[cfg(test)]
    pub revision: u64,
    pub request_generation: u64,
    pub active_generation: u64,
    pub desired_device: Option<String>,
    /// Status of the accepted output, not an unaccepted open candidate.
    pub status: AudioOutputStatus,
    pub active: Option<OutputCandidate>,
    pub candidate: Option<OutputCandidate>,
    pub candidate_status: Option<AudioOutputStatus>,
}

/// Shared synchronous gate. Hold it only around short acceptance operations.
/// Lock order for later integration is playback coordinator then this gate.
pub struct OutputSelectionGate<'a> {
    state: MutexGuard<'a, State>,
    snapshots: &'a watch::Sender<AudioSnapshot>,
    retired: Vec<OutputCandidate>,
    retired_snapshots: Vec<AudioSnapshot>,
}

impl OutputSelectionGate<'_> {
    pub fn request_generation(&self) -> u64 {
        self.state.request_generation
    }

    pub fn active_candidate(&self) -> Option<&OutputCandidate> {
        self.state.active.as_ref()
    }

    pub fn accept_candidate(&mut self, generation: u64) -> Result<(), ()> {
        if generation != self.state.request_generation {
            return Err(());
        }
        let candidate = match &self.state.candidate {
            CandidateState::Ready(candidate) if candidate.generation == generation => {
                candidate.clone()
            }
            _ => return Err(()),
        };
        let health_guard = candidate.health.0.error.lock().unwrap();
        if health_guard.is_some() {
            return Err(());
        }
        if let Some(active) = self.state.active.replace(candidate.clone()) {
            if !self
                .retired
                .iter()
                .any(|retired| retired.generation == active.generation)
            {
                self.retired.push(active);
            }
        }
        self.state.active_generation = generation;
        self.state.status = candidate.status;
        self.state.recovery_attempted = false;
        self.retired_snapshots
            .push(self.state.publish(self.snapshots));
        drop(health_guard);
        Ok(())
    }

    /// Move old candidates out, release this gate, then drop the returned list.
    pub fn take_retired(&mut self) -> Vec<OutputCandidate> {
        std::mem::take(&mut self.retired)
    }
}

pub struct AudioManager {
    requests: Arc<watch::Sender<Request>>,
    state: Arc<Mutex<State>>,
    snapshots: watch::Sender<AudioSnapshot>,
    #[cfg(test)]
    error_tx: mpsc::UnboundedSender<ErrorEvent>,
    #[cfg(test)]
    topology_checks: watch::Receiver<usize>,
    #[cfg(test)]
    topology_observation_barrier: TopologyObservationBarrier,
}

impl AudioManager {
    #[cfg(test)]
    pub(crate) fn test_new(desired: Option<String>) -> Self {
        let mut initial_state = State::new();
        initial_state.request_generation = 1;
        initial_state.desired = desired.clone();
        let state = Arc::new(Mutex::new(initial_state));
        let request = Request {
            generation: 1,
            desired,
            topology_change: false,
        };
        let (requests, _) = watch::channel(request);
        let (snapshots, _) = watch::channel(state.lock().unwrap().snapshot());
        let (error_tx, _errors) = mpsc::unbounded_channel();
        Self {
            requests: Arc::new(requests),
            state,
            snapshots,
            error_tx,
            #[cfg(test)]
            topology_checks: watch::channel(0).1,
            #[cfg(test)]
            topology_observation_barrier: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Option<Arc<dyn Backend>>) -> (Self, tokio::task::JoinHandle<()>) {
        Self::with_initial_backend(None, backend)
    }

    /// Start opening the persisted output selection as the manager's first
    /// request. This avoids opening the system default before the UI can submit
    /// its saved selection.
    pub fn new_with_device(desired: Option<String>) -> (Self, tokio::task::JoinHandle<()>) {
        Self::with_initial_backend(desired, None)
    }

    fn with_initial_backend(
        desired: Option<String>,
        backend: Option<Arc<dyn Backend>>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        Self::with_initial_backend_and_interval(desired, backend, TOPOLOGY_POLL_INTERVAL)
    }

    fn with_initial_backend_and_interval(
        desired: Option<String>,
        backend: Option<Arc<dyn Backend>>,
        topology_poll_interval: Duration,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let mut initial_state = State::new();
        initial_state.request_generation = 1;
        initial_state.desired = desired.clone();
        let state = Arc::new(Mutex::new(initial_state));
        let initial = Request {
            generation: 1,
            desired: desired.clone(),
            topology_change: false,
        };
        let (requests, request_rx) = watch::channel(initial.clone());
        let requests = Arc::new(requests);
        let (snapshots, _snapshots_rx) = watch::channel(state.lock().unwrap().snapshot());
        let (error_tx, errors) = mpsc::unbounded_channel();
        #[cfg(test)]
        let test_error_tx = error_tx.clone();
        #[cfg(test)]
        let (topology_check_tx, topology_checks) = watch::channel(0);
        #[cfg(test)]
        let topology_observation_barrier = Arc::new(Mutex::new(None));
        let backend = backend.unwrap_or_else(|| Arc::new(RodioBackend));
        let actor = Actor {
            requests: request_rx,
            request_tx: Arc::downgrade(&requests),
            state: Arc::clone(&state),
            snapshots: snapshots.clone(),
            errors: Some(errors),
            error_tx,
            backend,
            topology_poll_interval,
            #[cfg(test)]
            topology_check_tx,
            #[cfg(test)]
            topology_observation_barrier: Arc::clone(&topology_observation_barrier),
        };
        let task = tokio::spawn(actor.run());
        (
            Self {
                requests,
                state,
                snapshots,
                #[cfg(test)]
                error_tx: test_error_tx,
                #[cfg(test)]
                topology_checks,
                #[cfg(test)]
                topology_observation_barrier,
            },
            task,
        )
    }

    /// Synchronously advances the request generation before queuing work.
    pub fn set_device(&self, desired: Option<String>) {
        let (old_request, old_snapshot, retired) = {
            let mut state = self.state.lock().unwrap();
            state.request_generation = state
                .request_generation
                .checked_add(1)
                .expect("audio request generation exhausted");
            let selection_changed = state.desired != desired;
            state.desired = desired.clone();
            state.topology_change = false;
            state.recovery_attempted = false;
            if selection_changed {
                state.topology_signature = None;
            }
            let retired = if let CandidateState::Ready(candidate) =
                std::mem::replace(&mut state.candidate, CandidateState::Pending)
            {
                Some(candidate)
            } else {
                None
            };
            let request = Request {
                generation: state.request_generation,
                desired,
                topology_change: false,
            };
            let old_request = self.requests.send_replace(request);
            let old_snapshot = state.publish(&self.snapshots);
            (old_request, old_snapshot, retired)
        };
        drop(old_request);
        drop(old_snapshot);
        drop(retired);
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        self.state.lock().unwrap().snapshot()
    }

    pub fn subscribe(&self) -> watch::Receiver<AudioSnapshot> {
        self.snapshots.subscribe()
    }

    pub fn selection_gate(&self) -> OutputSelectionGate<'_> {
        OutputSelectionGate {
            state: self.state.lock().unwrap(),
            snapshots: &self.snapshots,
            retired: Vec::new(),
            retired_snapshots: Vec::new(),
        }
    }

    #[cfg(test)]
    async fn report_health_error_and_wait(&self, health: StreamHealth, message: String) {
        assert!(health.invalidate(message.clone()));
        let (ack, received) = oneshot::channel();
        self.error_tx
            .send(ErrorEvent {
                health,
                message,
                ack: Some(ack),
            })
            .unwrap();
        received.await.unwrap();
    }

    #[cfg(test)]
    pub(crate) fn test_publish_candidate(&self, candidate: OutputCandidate) {
        let (retired, old_snapshot) = {
            let mut state = self.state.lock().unwrap();
            let retired = std::mem::replace(&mut state.candidate, CandidateState::Ready(candidate));
            let retired = match retired {
                CandidateState::Ready(candidate) => Some(candidate),
                CandidateState::Pending | CandidateState::Failed(_) => None,
            };
            let old_snapshot = state.publish(&self.snapshots);
            (retired, old_snapshot)
        };
        drop(retired);
        drop(old_snapshot);
    }
}

struct Completion {
    generation: u64,
    desired: Option<String>,
    result: Result<Opened, String>,
}

struct Opened {
    mixer: Mixer,
    lease: StreamLease,
    resolved: String,
    fallback: bool,
    health: StreamHealth,
}

impl Opened {
    fn stream(
        stream: MixerDeviceSink,
        resolved: String,
        fallback: bool,
        health: StreamHealth,
    ) -> Self {
        Self {
            mixer: stream.mixer().clone(),
            lease: StreamLease::new(stream),
            resolved,
            fallback,
            health,
        }
    }
}

trait Backend: Send + Sync + 'static {
    fn open(
        &self,
        generation: u64,
        desired: Option<String>,
        errors: mpsc::UnboundedSender<ErrorEvent>,
    ) -> Result<Opened, String>;

    fn topology_signature(
        &self,
        _selected_name: Option<&str>,
    ) -> Result<TopologySignature, String> {
        Ok(TopologySignature::unchanged())
    }
}

struct Actor {
    requests: watch::Receiver<Request>,
    request_tx: Weak<watch::Sender<Request>>,
    state: Arc<Mutex<State>>,
    snapshots: watch::Sender<AudioSnapshot>,
    errors: Option<mpsc::UnboundedReceiver<ErrorEvent>>,
    error_tx: mpsc::UnboundedSender<ErrorEvent>,
    backend: Arc<dyn Backend>,
    topology_poll_interval: Duration,
    #[cfg(test)]
    topology_check_tx: watch::Sender<usize>,
    #[cfg(test)]
    topology_observation_barrier: TopologyObservationBarrier,
}

type TopologyCheckHandle =
    tokio::task::JoinHandle<(u64, Option<String>, Result<TopologySignature, String>)>;

#[cfg(test)]
type TopologyObservationBarrier = Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

impl Actor {
    async fn run(mut self) {
        let mut opening: Option<(u64, tokio::task::JoinHandle<Completion>)> = None;
        let mut topology_check: Option<TopologyCheckHandle> = None;
        let mut topology = tokio::time::interval(self.topology_poll_interval);
        topology.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_started_generation = 0;
        loop {
            if opening.is_none() {
                let request = self.latest_request();
                if request.generation > last_started_generation {
                    last_started_generation = request.generation;
                    if request.topology_change {
                        info!("Reconfiguring output after topology change");
                    }
                    opening = Some((
                        request.generation,
                        self.spawn_open(request.generation, request.desired),
                    ));
                }
            }

            tokio::select! {
                changed = self.requests.changed() => {
                    if changed.is_err() {
                        if let Some((_, opening)) = opening.take() {
                            let _ = opening.await;
                        }
                        if let Some(topology_check) = topology_check.take() {
                            let _ = topology_check.await;
                        }
                        return;
                    }
                    let _ = self.requests.borrow_and_update();
                }
                completion = async { (&mut opening.as_mut().expect("opening exists").1).await }, if opening.is_some() => {
                    let (generation, _) = opening.take().unwrap();
                    self.finish(generation, completion);
                }
                _ = topology.tick(), if topology_check.is_none() => {
                    let backend = Arc::clone(&self.backend);
                    let request = self.latest_request();
                    let selected = request.desired;
                    let generation = request.generation;
                    topology_check = Some(tokio::task::spawn_blocking(move || {
                        let signature = backend.topology_signature(selected.as_deref());
                        (generation, selected, signature)
                    }));
                }
                signature = async { (&mut topology_check.as_mut().expect("topology check exists")).await }, if topology_check.is_some() => {
                    topology_check = None;
                    match signature {
                        Ok((generation, selection, Ok(signature))) => {
                            #[cfg(test)]
                            {
                                let barrier = self
                                    .topology_observation_barrier
                                    .lock()
                                    .unwrap()
                                    .take();
                                if let Some((entered, release)) = barrier {
                                    let _ = entered.send(());
                                    let _ = release.await;
                                }
                            }
                            let _ = self.topology_observation(generation, &selection, &signature);
                        }
                        Ok((generation, selection, Err(error))) => {
                            let latest = self.latest_request();
                            if generation == latest.generation && selection == latest.desired {
                                warn!("Could not inspect audio topology: {error}");
                            }
                        }
                        Err(error) => warn!("Audio topology check failed: {error}"),
                    }
                    #[cfg(test)]
                    {
                        let checks = *self.topology_check_tx.borrow() + 1;
                        self.topology_check_tx.send_replace(checks);
                    }
                }
                error = async { self.errors.as_mut().expect("enabled error receiver").recv().await }, if self.errors.is_some() => {
                    match error {
                        Some(event) => {
                            self.stream_error(event.health, event.message);
                            if let Some(ack) = event.ack {
                                let _ = ack.send(());
                            }
                        }
                        None => self.errors = None,
                    }
                }
            }
        }
    }

    /// The state mutex is authoritative; watch notifications only wake this
    /// actor. Reading the latest state after every event prevents lost or
    /// regressed requests when a request races with an open completion.
    fn latest_request(&self) -> Request {
        let state = self.state.lock().unwrap();
        Request {
            generation: state.request_generation,
            desired: state.desired.clone(),
            topology_change: state.topology_change,
        }
    }

    fn topology_observation(
        &self,
        observed_generation: u64,
        observed_selection: &Option<String>,
        current: &TopologySignature,
    ) -> bool {
        let Some(requests) = self.request_tx.upgrade() else {
            return false;
        };
        let (old_request, old_snapshot, retired) = {
            let mut state = self.state.lock().unwrap();
            if state.request_generation != observed_generation
                || state.desired != *observed_selection
            {
                return false;
            } else if state.topology_signature.is_none() {
                state.topology_signature = Some(current.clone());
                (None, None, None)
            } else {
                let relevant = state.topology_signature.as_ref().is_some_and(|previous| {
                    let default_changed = previous.default_output != current.default_output;
                    let selected_changed = previous.selected != current.selected;
                    match state.desired.as_deref() {
                        None => default_changed,
                        Some(selected) => {
                            let active_selected = state.active.as_ref().is_some_and(|candidate| {
                                candidate.resolved_device == selected
                                    && candidate.status == AudioOutputStatus::Stable
                                    && candidate.health.0.error.lock().unwrap().is_none()
                            });
                            let candidate_selected = matches!(
                                &state.candidate,
                                CandidateState::Ready(candidate)
                                    if candidate.resolved_device == selected
                                        && candidate.status == AudioOutputStatus::Stable
                                        && candidate.health.0.error.lock().unwrap().is_none()
                            );
                            if active_selected || candidate_selected {
                                selected_changed
                            } else {
                                selected_changed || default_changed
                            }
                        }
                    }
                });
                state.topology_signature = Some(current.clone());
                if relevant {
                    state.request_generation = state
                        .request_generation
                        .checked_add(1)
                        .expect("audio request generation exhausted");
                    state.topology_change = true;
                    let retired = if let CandidateState::Ready(candidate) =
                        std::mem::replace(&mut state.candidate, CandidateState::Pending)
                    {
                        Some(candidate)
                    } else {
                        None
                    };
                    let request = Request {
                        generation: state.request_generation,
                        desired: state.desired.clone(),
                        topology_change: true,
                    };
                    let old_request = requests.send_replace(request);
                    let old_snapshot = state.publish(&self.snapshots);
                    (Some(old_request), Some(old_snapshot), retired)
                } else {
                    (None, None, None)
                }
            }
        };
        drop(old_request);
        drop(old_snapshot);
        drop(retired);
        true
    }

    fn spawn_open(
        &self,
        generation: u64,
        desired: Option<String>,
    ) -> tokio::task::JoinHandle<Completion> {
        let backend = Arc::clone(&self.backend);
        let errors = self.error_tx.clone();
        tokio::task::spawn_blocking(move || Completion {
            generation,
            desired: desired.clone(),
            result: backend.open(generation, desired, errors),
        })
    }

    fn finish(&mut self, generation: u64, result: Result<Completion, tokio::task::JoinError>) {
        let completion = match result {
            Ok(completion) => completion,
            Err(error) => {
                if self.state.lock().unwrap().request_generation == generation {
                    self.fail(generation, AudioOutputStatus::Failed(error.to_string()));
                }
                return;
            }
        };
        match completion.result {
            Ok(opened) => {
                let (retired, old_snapshot, failure) = {
                    let mut state = self.state.lock().unwrap();
                    if state.request_generation != completion.generation {
                        (None, None, None)
                    } else {
                        let candidate = OutputCandidate {
                            generation: completion.generation,
                            desired_device: completion.desired,
                            resolved_device: opened.resolved,
                            status: if opened.fallback {
                                AudioOutputStatus::DegradedFallback
                            } else {
                                AudioOutputStatus::Stable
                            },
                            mixer: opened.mixer,
                            lease: opened.lease,
                            health: opened.health,
                        };
                        let health = candidate.health.clone();
                        let health_guard = health.0.error.lock().unwrap();
                        if let Some(message) = health_guard.clone() {
                            drop(health_guard);
                            (Some(candidate), None, Some(message))
                        } else {
                            let old_candidate = std::mem::replace(
                                &mut state.candidate,
                                CandidateState::Ready(candidate),
                            );
                            let retired = match old_candidate {
                                CandidateState::Ready(old) => Some(old),
                                CandidateState::Pending | CandidateState::Failed(_) => None,
                            };
                            let old_snapshot = state.publish(&self.snapshots);
                            drop(health_guard);
                            (retired, Some(old_snapshot), None)
                        }
                    }
                };
                drop(retired);
                drop(old_snapshot);
                if let Some(message) = failure {
                    error!(
                        "Audio stream failed while opening (gen {}): {}",
                        generation, message
                    );
                    self.fail(generation, AudioOutputStatus::Failed(message));
                }
            }
            Err(message) => {
                error!("Audio output open failed (gen {}): {}", generation, message);
                self.fail(generation, AudioOutputStatus::Failed(message));
            }
        }
    }

    fn fail(&mut self, generation: u64, failure: AudioOutputStatus) {
        let (retired, old_snapshot) = {
            let mut state = self.state.lock().unwrap();
            if state.request_generation != generation {
                return;
            }
            let old = match std::mem::replace(
                &mut state.candidate,
                CandidateState::Failed(failure.clone()),
            ) {
                CandidateState::Ready(candidate) => Some(candidate),
                CandidateState::Pending | CandidateState::Failed(_) => None,
            };
            if state.active.is_none() {
                state.status = failure;
            }
            let old_snapshot = state.publish(&self.snapshots);
            (old, old_snapshot)
        };
        drop(retired);
        drop(old_snapshot);
    }

    fn stream_error(&mut self, health: StreamHealth, message: String) {
        let (retired, old_snapshot, retry, old_request) = {
            let mut state = self.state.lock().unwrap();
            let mut retired = Vec::new();
            let active_matches = state
                .active
                .as_ref()
                .is_some_and(|candidate| candidate.health.id() == health.id());
            if active_matches {
                if let Some(active) = state.active.take() {
                    retired.push(active);
                }
                state.active_generation = 0;
                state.status = AudioOutputStatus::Failed(message.clone());
            }
            let candidate_matches = matches!(
                &state.candidate,
                CandidateState::Ready(candidate) if candidate.health.id() == health.id()
            );
            if candidate_matches {
                if let CandidateState::Ready(candidate) = std::mem::replace(
                    &mut state.candidate,
                    CandidateState::Failed(AudioOutputStatus::Failed(message.clone())),
                ) {
                    retired.push(candidate);
                }
            } else if active_matches {
                if let CandidateState::Ready(candidate) =
                    std::mem::replace(&mut state.candidate, CandidateState::Pending)
                {
                    retired.push(candidate);
                }
            }
            if !active_matches && !candidate_matches {
                return;
            }
            if !active_matches && state.active.is_none() {
                state.status = AudioOutputStatus::Failed(message.clone());
            }
            let retry = active_matches && !state.recovery_attempted;
            if retry {
                state.recovery_attempted = true;
                state.status = AudioOutputStatus::Failed(message);
                state.request_generation = state
                    .request_generation
                    .checked_add(1)
                    .expect("audio request generation exhausted");
                state.topology_change = true;
                let request = Request {
                    generation: state.request_generation,
                    desired: state.desired.clone(),
                    topology_change: true,
                };
                let requests = self.request_tx.upgrade();
                let old_request = requests.as_ref().map(|tx| tx.send_replace(request));
                state.candidate = CandidateState::Pending;
                state.status = AudioOutputStatus::Reconfiguring;
                let old_snapshot = state.publish(&self.snapshots);
                (retired, old_snapshot, retry, old_request)
            } else {
                let old_snapshot = state.publish(&self.snapshots);
                (retired, old_snapshot, retry, None)
            }
        };
        drop(retired);
        drop(old_snapshot);
        drop(old_request);
        if retry {
            info!("Reopening output after active stream failure");
        }
    }
}

struct RodioBackend;

impl Backend for RodioBackend {
    fn open(
        &self,
        _generation: u64,
        desired: Option<String>,
        errors: mpsc::UnboundedSender<ErrorEvent>,
    ) -> Result<Opened, String> {
        let host = rodio::cpal::default_host();
        let devices = host
            .output_devices()
            .map(|devices| {
                let devices = devices.collect::<Vec<_>>();
                let names = devices
                    .iter()
                    .enumerate()
                    .filter_map(|(index, device)| {
                        device
                            .description()
                            .ok()
                            .map(|desc| (desc.name().to_string(), index.to_string()))
                    })
                    .collect();
                (names, devices)
            })
            .map_err(|error| error.to_string());
        let default_device = host.default_output_device();
        let default = default_device
            .as_ref()
            .map(|device| {
                (
                    device
                        .description()
                        .map(|desc| desc.name().to_string())
                        .unwrap_or_else(|_| "System Default".into()),
                    "default".into(),
                )
            })
            .ok_or_else(|| "no host default output device".to_owned());
        let default_for_open = default_device;
        let (names, devices) = match devices {
            Ok(devices) => (Ok(devices.0), devices.1),
            Err(error) => (Err(error), Vec::new()),
        };
        open_candidate(desired.as_deref(), names, default, |id| {
            let device = if id == "default" {
                (default_for_open
                    .as_ref()
                    .cloned()
                    .ok_or_else(|| "host default disappeared".to_owned())?,)
                    .0
            } else {
                let index: usize = id.parse().map_err(|_| "invalid output index".to_owned())?;
                devices
                    .get(index)
                    .cloned()
                    .ok_or_else(|| "selected output disappeared".to_owned())?
            };
            let resolved = device
                .description()
                .map(|desc| desc.name().to_string())
                .unwrap_or_else(|_| "System Default".into());
            open_device_stream(device, resolved, false, &errors)
        })
    }

    fn topology_signature(&self, selected_name: Option<&str>) -> Result<TopologySignature, String> {
        let host = rodio::cpal::default_host();
        let default_output = match host.default_output_device() {
            Some(device) => Some(device_config_signature(&device)?),
            None => None,
        };
        let devices = host.output_devices().map_err(|error| error.to_string())?;
        let mut selected_matches = Vec::new();
        for device in devices {
            let name = device
                .description()
                .map(|desc| desc.name().to_string())
                .map_err(|error| error.to_string())?;
            if selected_name == Some(name.as_str()) {
                selected_matches.push(device);
            }
        }
        let selected = if selected_name.is_some() {
            let match_count = selected_matches.len();
            let config = if match_count == 1 {
                Some(device_config_signature(&selected_matches[0])?)
            } else {
                None
            };
            Some(SelectedDeviceSignature {
                match_count,
                config,
            })
        } else {
            None
        };
        Ok(TopologySignature {
            default_output,
            selected,
        })
    }
}

fn device_config_signature(device: &rodio::cpal::Device) -> Result<DeviceConfigSignature, String> {
    let name = device
        .description()
        .map(|desc| desc.name().to_string())
        .map_err(|error| error.to_string())?;
    let config = device
        .default_output_config()
        .map_err(|error| error.to_string())?;
    Ok(DeviceConfigSignature {
        name,
        sample_rate: config.sample_rate(),
        channels: config.channels(),
        sample_format: format!("{:?}", config.sample_format()),
    })
}

fn open_device_stream(
    device: rodio::cpal::Device,
    resolved: String,
    fallback: bool,
    errors: &mpsc::UnboundedSender<ErrorEvent>,
) -> Result<Opened, String> {
    let initial =
        DeviceSinkBuilder::from_device(device.clone()).map_err(|error| error.to_string())?;
    let initial_error = match open_stream_attempt(initial, &resolved, errors) {
        Ok(opened) => return Ok(Opened { fallback, ..opened }),
        Err(error) => error,
    };

    let configs = device
        .supported_output_configs()
        .map_err(|error| error.to_string())?;
    for config in configs {
        let builder = DeviceSinkBuilder::default()
            .with_device(device.clone())
            .with_supported_config(&config.with_max_sample_rate());
        match open_stream_attempt(builder, &resolved, errors) {
            Ok(opened) => return Ok(Opened { fallback, ..opened }),
            Err(error) => warn!("Output config open failed for {resolved:?}: {error}"),
        }
    }
    Err(initial_error)
}

fn open_stream_attempt(
    builder: DeviceSinkBuilder<impl FnMut(rodio::cpal::StreamError) + Send + 'static>,
    resolved: &str,
    errors: &mpsc::UnboundedSender<ErrorEvent>,
) -> Result<Opened, String> {
    let health = StreamHealth::new();
    let callback_health = health.clone();
    let callback_errors = errors.clone();
    let builder = builder.with_error_callback(move |error| {
        let _ = report_stream_health_error(
            &callback_errors,
            callback_health.clone(),
            error.to_string(),
        );
    });
    let stream = builder.open_stream().map_err(|error| error.to_string())?;
    Ok(Opened::stream(stream, resolved.to_owned(), false, health))
}

fn open_candidate(
    desired: Option<&str>,
    devices: Result<Vec<(String, String)>, String>,
    default: Result<(String, String), String>,
    mut open: impl FnMut(&str) -> Result<Opened, String>,
) -> Result<Opened, String> {
    let selected = match (desired, devices) {
        (Some(name), Ok(devices)) => {
            let index =
                resolve_device_index(devices.iter().map(|(name, _)| Some(name.clone())), name)?;
            index.map(|index| devices[index].1.clone())
        }
        (Some(name), Err(error)) => {
            warn!("Could not enumerate outputs for {name:?}: {error}; using host default");
            None
        }
        (None, _) => None,
    };
    if let Some(selected) = selected {
        match open(&selected) {
            Ok(mut opened) => {
                opened.fallback = false;
                return Ok(opened);
            }
            Err(error) => warn!("Selected output failed: {error}; using host default"),
        }
    }
    let (_, default_id) = default?;
    let mut opened = open(&default_id)?;
    opened.fallback = desired.is_some();
    Ok(opened)
}

fn resolve_device_index(
    names: impl IntoIterator<Item = Option<String>>,
    requested: &str,
) -> Result<Option<usize>, String> {
    let matches = names
        .into_iter()
        .enumerate()
        .filter_map(|(index, name)| (name.as_deref() == Some(requested)).then_some(index))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [index] => Ok(Some(*index)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    struct DropProbe {
        manager_state: Arc<Mutex<State>>,
        dropped_outside_gate: Arc<AtomicBool>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.dropped_outside_gate
                .store(self.manager_state.try_lock().is_ok(), Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn active_error_retires_displaced_candidate_outside_state_lock() {
        let (manager, worker) = AudioManager::with_backend(Some(Arc::new(FakeBackend::new([
            Ok(opened("Accepted", false)),
            Ok(opened("New candidate", false)),
            Ok(opened("Recovered", false)),
        ]))));
        let active = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(active.generation).unwrap();
        }
        manager.set_device(Some("New candidate".into()));
        let new_candidate = candidate(&manager, 2).await;
        let probe_drop = Arc::new(AtomicBool::new(false));
        let state = Arc::clone(&manager.state);
        let replacement = OutputCandidate {
            lease: StreamLease(Arc::new(Mutex::new(DropProbe {
                manager_state: state,
                dropped_outside_gate: Arc::clone(&probe_drop),
            }))),
            ..new_candidate.clone()
        };
        {
            let mut state = manager.state.lock().unwrap();
            state.candidate = CandidateState::Ready(replacement);
        }
        drop(new_candidate);
        let (ack, received) = oneshot::channel();
        manager
            .error_tx
            .send(ErrorEvent {
                health: active.health.clone(),
                message: "accepted output failed".into(),
                ack: Some(ack),
            })
            .unwrap();
        received.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if probe_drop.load(Ordering::SeqCst) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(probe_drop.load(Ordering::SeqCst));
        let recovered = candidate(&manager, 3).await;
        assert_eq!(recovered.generation, 3);
        let snapshot = manager.snapshot();
        assert!(snapshot.active.is_none());
        assert!(snapshot.request_generation >= 3);
        assert!(snapshot.candidate.is_some());
        drop(manager);
        worker.await.unwrap();
    }

    struct FakeBackend(Mutex<VecDeque<Result<Opened, String>>>);

    impl FakeBackend {
        fn new(results: impl IntoIterator<Item = Result<Opened, String>>) -> Self {
            Self(Mutex::new(results.into_iter().collect()))
        }
    }

    impl Backend for FakeBackend {
        fn open(
            &self,
            _: u64,
            _: Option<String>,
            _: mpsc::UnboundedSender<ErrorEvent>,
        ) -> Result<Opened, String> {
            self.0.lock().unwrap().pop_front().unwrap()
        }
    }

    type FakeBackendFn = Box<
        dyn Fn(u64, Option<String>, mpsc::UnboundedSender<ErrorEvent>) -> Result<Opened, String>
            + Send,
    >;
    type OpenRequests = Arc<Mutex<Vec<(u64, Option<String>)>>>;

    struct FakeFn(Mutex<FakeBackendFn>);

    impl Backend for FakeFn {
        fn open(
            &self,
            generation: u64,
            desired: Option<String>,
            errors: mpsc::UnboundedSender<ErrorEvent>,
        ) -> Result<Opened, String> {
            (self.0.lock().unwrap())(generation, desired, errors)
        }
    }

    struct MonitoredBackend {
        opens: Mutex<VecDeque<Result<Opened, String>>>,
        topology: Mutex<VecDeque<Result<TopologySignature, String>>>,
        last_topology: Mutex<TopologySignature>,
        open_requests: OpenRequests,
        topology_entered: Option<tokio::sync::mpsc::UnboundedSender<()>>,
        topology_release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        open_health: Arc<Mutex<Vec<StreamHealth>>>,
    }

    impl MonitoredBackend {
        fn new(
            opens: impl IntoIterator<Item = Result<Opened, String>>,
            topology: impl IntoIterator<Item = Result<TopologySignature, String>>,
        ) -> Self {
            Self {
                opens: Mutex::new(opens.into_iter().collect()),
                topology: Mutex::new(topology.into_iter().collect()),
                last_topology: Mutex::new(TopologySignature::unchanged()),
                open_requests: Arc::new(Mutex::new(Vec::new())),
                topology_entered: None,
                topology_release: Mutex::new(None),
                open_health: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn blocked_topology(
            opens: impl IntoIterator<Item = Result<Opened, String>>,
            signature: TopologySignature,
            entered: tokio::sync::mpsc::UnboundedSender<()>,
            release: std::sync::mpsc::Receiver<()>,
        ) -> Self {
            Self {
                opens: Mutex::new(opens.into_iter().collect()),
                topology: Mutex::new(VecDeque::from([Ok(signature)])),
                last_topology: Mutex::new(TopologySignature::unchanged()),
                open_requests: Arc::new(Mutex::new(Vec::new())),
                topology_entered: Some(entered),
                topology_release: Mutex::new(Some(release)),
                open_health: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl Backend for MonitoredBackend {
        fn open(
            &self,
            generation: u64,
            desired: Option<String>,
            _: mpsc::UnboundedSender<ErrorEvent>,
        ) -> Result<Opened, String> {
            self.open_requests
                .lock()
                .unwrap()
                .push((generation, desired));
            let opened = self.opens.lock().unwrap().pop_front().unwrap()?;
            self.open_health.lock().unwrap().push(opened.health.clone());
            Ok(opened)
        }

        fn topology_signature(&self, _: Option<&str>) -> Result<TopologySignature, String> {
            if let Some(entered) = &self.topology_entered {
                let _ = entered.send(());
                if let Some(release) = self.topology_release.lock().unwrap().take() {
                    let _ = release.recv();
                }
            }
            let next = self
                .topology
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(self.last_topology.lock().unwrap().clone()));
            if let Ok(signature) = &next {
                *self.last_topology.lock().unwrap() = signature.clone();
            }
            next
        }
    }

    fn topology(
        default_name: &str,
        selected: Option<(&str, usize, Option<u32>)>,
    ) -> TopologySignature {
        let config = |name: &str, sample_rate| DeviceConfigSignature {
            name: name.into(),
            sample_rate,
            channels: 2,
            sample_format: "F32".into(),
        };
        TopologySignature {
            default_output: Some(config(default_name, 44_100)),
            selected: selected.map(|(name, match_count, sample_rate)| SelectedDeviceSignature {
                match_count,
                config: sample_rate.map(|rate| config(name, rate)),
            }),
        }
    }

    async fn topology_poll(manager: &AudioManager, expected: usize) {
        let mut polls = manager.topology_checks.clone();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if *polls.borrow_and_update() >= expected {
                    break;
                }
                polls.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    fn topology_observation_barrier(
        manager: &AudioManager,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *manager.topology_observation_barrier.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    fn opened(name: &str, fallback: bool) -> Opened {
        Opened {
            mixer: rodio::mixer::mixer(NonZero::new(2).unwrap(), NonZero::new(44_100).unwrap()).0,
            lease: StreamLease::fake(),
            resolved: name.into(),
            fallback,
            health: StreamHealth::new(),
        }
    }

    #[allow(dead_code)]
    fn opened_with_health(name: &str, fallback: bool, health: StreamHealth) -> Opened {
        Opened {
            health,
            ..opened(name, fallback)
        }
    }

    async fn candidate(manager: &AudioManager, generation: u64) -> OutputCandidate {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut receiver = manager.subscribe();
            loop {
                let snapshot = manager.snapshot();
                if let Some(candidate) = snapshot.candidate {
                    if candidate.generation == generation {
                        return candidate;
                    }
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn initial_device_selection_is_seeded_before_first_open() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let backend_seen = Arc::clone(&seen);
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(
            move |generation, desired, _| {
                backend_seen
                    .lock()
                    .unwrap()
                    .push((generation, desired.clone()));
                Ok(opened("Selected", false))
            },
        ))));
        let (manager, worker) =
            AudioManager::with_initial_backend(Some("Selected".into()), Some(backend));
        let candidate = candidate(&manager, 1).await;
        assert_eq!(candidate.desired_device.as_deref(), Some("Selected"));
        assert_eq!(*seen.lock().unwrap(), [(1, Some("Selected".into()))]);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn default_mode_reopens_when_default_topology_changes() {
        let backend = Arc::new(MonitoredBackend::new(
            [Ok(opened("Speakers", false)), Ok(opened("Dock", false))],
            [Ok(topology("Speakers", None)), Ok(topology("Dock", None))],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            None,
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        topology_poll(&manager, 2).await;
        let current = candidate(&manager, 2).await;
        assert_eq!(current.resolved_device, "Dock");
        assert_eq!(manager.snapshot().desired_device, None);
        assert_eq!(
            *backend.open_requests.lock().unwrap(),
            [(1, None), (2, None)]
        );
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn unchanged_topology_does_not_repeat_a_failed_reopen() {
        let backend = Arc::new(MonitoredBackend::new(
            [
                Ok(opened("Speakers", false)),
                Err("new default could not be opened".into()),
            ],
            [
                Ok(topology("Speakers", None)),
                Ok(topology("Dock", None)),
                Ok(topology("Dock", None)),
                Ok(topology("Dock", None)),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            None,
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        topology_poll(&manager, 4).await;
        let snapshot = manager.snapshot();
        assert_eq!(snapshot.request_generation, 2);
        assert!(matches!(
            snapshot.candidate_status,
            Some(AudioOutputStatus::Failed(_))
        ));
        assert_eq!(snapshot.active_generation, 1);
        assert_eq!(backend.open_requests.lock().unwrap().len(), 2);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn selected_healthy_output_ignores_unrelated_default_changes_and_unchanged_polls() {
        let selected = Some(("Headset", 1, Some(48_000)));
        let backend = Arc::new(MonitoredBackend::new(
            [Ok(opened("Headset", false))],
            [
                Ok(topology("Speakers", selected)),
                Ok(topology("Dock", selected)),
                Ok(topology("Dock", selected)),
                Ok(topology("Dock", selected)),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            Some("Headset".into()),
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        topology_poll(&manager, 4).await;
        assert_eq!(manager.snapshot().request_generation, 1);
        assert_eq!(backend.open_requests.lock().unwrap().len(), 1);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn selected_device_disappearance_falls_back_and_restoration_retries_saved_name() {
        let backend = Arc::new(MonitoredBackend::new(
            [
                Ok(opened("Headset", false)),
                Ok(opened("Speakers", true)),
                Ok(opened("Headset", false)),
            ],
            [
                Ok(topology("Speakers", Some(("Headset", 1, Some(48_000))))),
                Ok(topology("Speakers", Some(("Headset", 0, None)))),
                Ok(topology("Dock", Some(("Headset", 1, Some(48_000))))),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            Some("Headset".into()),
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        let fallback = candidate(&manager, 2).await;
        assert_eq!(fallback.resolved_device, "Speakers");
        assert_eq!(fallback.status, AudioOutputStatus::DegradedFallback);
        assert_eq!(
            manager.snapshot().desired_device.as_deref(),
            Some("Headset")
        );
        let restored = candidate(&manager, 3).await;
        assert_eq!(restored.resolved_device, "Headset");
        assert_eq!(restored.status, AudioOutputStatus::Stable);
        assert_eq!(restored.desired_device.as_deref(), Some("Headset"));
        assert_eq!(
            *backend.open_requests.lock().unwrap(),
            [
                (1, Some("Headset".into())),
                (2, Some("Headset".into())),
                (3, Some("Headset".into())),
            ]
        );
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn topology_error_preserves_baseline_and_next_success_detects_change() {
        let backend = Arc::new(MonitoredBackend::new(
            [Ok(opened("Speakers", false)), Ok(opened("Dock", false))],
            [
                Ok(topology("Speakers", None)),
                Err("temporary enumeration error".into()),
                Ok(topology("Dock", None)),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            None,
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let _first = candidate(&manager, 1).await;
        topology_poll(&manager, 2).await;
        assert_eq!(manager.snapshot().request_generation, 1);
        topology_poll(&manager, 3).await;
        let current = candidate(&manager, 2).await;
        assert_eq!(current.resolved_device, "Dock");
        assert_eq!(backend.open_requests.lock().unwrap().len(), 2);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn stale_topology_observation_does_not_advance_or_seed_new_selection() {
        let backend = Arc::new(MonitoredBackend::new(
            [
                Ok(opened("Headset", false)),
                Ok(opened("Speakers", false)),
                Ok(opened("Speakers", false)),
            ],
            [
                Ok(topology("Speakers", Some(("Headset", 1, Some(48_000))))),
                Ok(topology("Dock", Some(("Headset", 1, Some(48_000))))),
                Ok(topology("Dock", Some(("Speakers", 1, Some(44_100))))),
                Ok(topology("Dock", Some(("Speakers", 1, Some(48_000))))),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            Some("Headset".into()),
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        topology_poll(&manager, 1).await;
        let (entered, release) = topology_observation_barrier(&manager);
        entered.await.unwrap();
        manager.set_device(Some("Speakers".into()));
        let selected_generation = manager.snapshot().request_generation;
        release.send(()).unwrap();
        let selected = candidate(&manager, selected_generation).await;
        assert_eq!(selected.resolved_device, "Speakers");
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(selected.generation).unwrap();
        }
        topology_poll(&manager, 4).await;
        let changed = candidate(&manager, selected_generation + 1).await;
        assert_eq!(changed.resolved_device, "Speakers");
        assert_eq!(changed.generation, selected_generation + 1);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn fallback_reopens_after_default_changes_even_if_selection_still_resolves() {
        let backend = Arc::new(MonitoredBackend::new(
            [Ok(opened("Speakers", true)), Ok(opened("Dock", true))],
            [
                Ok(topology("Speakers", Some(("Headset", 1, Some(48_000))))),
                Ok(topology("Dock", Some(("Headset", 1, Some(48_000))))),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            Some("Headset".into()),
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        topology_poll(&manager, 2).await;
        let next = candidate(&manager, 2).await;
        assert_eq!(next.resolved_device, "Dock");
        assert_eq!(next.status, AudioOutputStatus::DegradedFallback);
        assert_eq!(
            *backend.open_requests.lock().unwrap(),
            [(1, Some("Headset".into())), (2, Some("Headset".into()))]
        );
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_waits_for_inflight_topology_enumeration() {
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let backend = Arc::new(MonitoredBackend::blocked_topology(
            [Ok(opened("Speakers", false))],
            topology("Speakers", None),
            entered_tx,
            release_rx,
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            None,
            Some(backend),
            Duration::from_millis(30),
        );
        entered_rx.recv().await.unwrap();
        drop(manager);
        tokio::task::yield_now().await;
        assert!(!worker.is_finished());
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn active_error_recovers_to_default_fallback() {
        let backend = Arc::new(MonitoredBackend::new(
            [
                Ok(opened("Headset", false)),
                Ok(opened("Speakers", true)),
                Ok(opened("Headset", false)),
            ],
            [
                Ok(topology("Speakers", Some(("Headset", 1, Some(48_000))))),
                Ok(topology("Speakers", Some(("Headset", 1, Some(48_000))))),
            ],
        ));
        let (manager, worker) = AudioManager::with_initial_backend_and_interval(
            Some("Headset".into()),
            Some(backend.clone()),
            Duration::from_millis(30),
        );
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        // Establish a stable baseline before injecting the stream failure. A
        // topology change is exercised separately, so this test isolates the
        // immediate active-error recovery request.
        topology_poll(&manager, 1).await;
        let health = backend.open_health.lock().unwrap()[0].clone();
        let errors = manager.error_tx.clone();
        assert!(report_stream_health_error(
            &errors,
            health,
            "selected output disconnected".into()
        ));
        let fallback = candidate(&manager, 2).await;
        assert_eq!(fallback.status, AudioOutputStatus::DegradedFallback);
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(fallback.generation).unwrap();
        }
        assert_eq!(
            manager.snapshot().desired_device.as_deref(),
            Some("Headset")
        );
        drop(manager);
        worker.await.unwrap();
    }

    #[test]
    fn exact_unique_name_resolution_only() {
        assert_eq!(
            resolve_device_index([Some("A".into()), Some("B".into())], "A"),
            Ok(Some(0))
        );
        assert_eq!(resolve_device_index([Some("A".into())], "a"), Ok(None));
        assert_eq!(
            resolve_device_index([Some("A".into()), Some("A".into())], "A"),
            Ok(None)
        );
        assert_eq!(
            resolve_device_index([None, Some("A".into())], "A"),
            Ok(Some(1))
        );
    }

    #[test]
    fn selected_open_failure_uses_default_and_keeps_requested_name() {
        let mut attempts = Vec::new();
        let opened = open_candidate(
            Some("Headset"),
            Ok(vec![("Headset".into(), "headset-id".into())]),
            Ok(("Speakers".into(), "default-id".into())),
            |id| {
                attempts.push(id.to_owned());
                if id == "headset-id" {
                    Err("open failed".into())
                } else {
                    Ok(opened("Speakers", true))
                }
            },
        )
        .unwrap();
        assert_eq!(attempts, ["headset-id", "default-id"]);
        assert_eq!(opened.resolved, "Speakers");
        assert!(opened.fallback);
    }

    #[test]
    fn missing_and_ambiguous_names_use_default_without_opening_a_random_match() {
        for devices in [
            vec![("Other".into(), "first".into())],
            vec![
                ("Headset".into(), "first".into()),
                ("Headset".into(), "second".into()),
            ],
        ] {
            let mut attempts = Vec::new();
            let opened = open_candidate(
                Some("Headset"),
                Ok(devices),
                Ok(("Speakers".into(), "default".into())),
                |id| {
                    attempts.push(id.to_owned());
                    Ok(opened("Speakers", true))
                },
            )
            .unwrap();
            assert_eq!(attempts, ["default"]);
            assert_eq!(opened.resolved, "Speakers");
            assert!(opened.fallback);
        }
    }

    #[tokio::test]
    async fn active_changes_only_after_current_candidate_is_accepted() {
        let backend = Arc::new(FakeBackend::new([
            Ok(opened("Speakers", false)),
            Ok(opened("Headset", false)),
        ]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let first = candidate(&manager, 1).await;
        let first_revision = manager.snapshot().revision;
        assert_eq!(manager.snapshot().active_generation, 0);
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(1).unwrap();
        }
        assert!(manager.snapshot().revision > first_revision);
        assert_eq!(
            manager.snapshot().active_generation,
            1,
            "initial active output is accepted explicitly"
        );
        assert!(first.lease.strong_count() > 1);
        manager.set_device(Some("Headset".into()));
        let generation = manager.snapshot().request_generation;
        let request_revision = manager.snapshot().revision;
        let next = candidate(&manager, generation).await;
        assert!(manager.snapshot().revision > request_revision);
        assert_eq!(manager.snapshot().active_generation, 1);
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(next.generation).unwrap();
            let retired = gate.take_retired();
            drop(gate);
            assert_eq!(
                retired
                    .iter()
                    .map(|item| item.generation)
                    .collect::<Vec<_>>(),
                [1]
            );
        }
        assert_eq!(manager.snapshot().active_generation, generation);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn candidate_is_rejected_after_a_newer_request_arrives() {
        let backend = Arc::new(FakeBackend::new([
            Ok(opened("Speakers", false)),
            Ok(opened("Headset", false)),
        ]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let old = candidate(&manager, 1).await;
        manager.set_device(Some("Headset".into()));
        let generation = manager.snapshot().request_generation;
        {
            let mut gate = manager.selection_gate();
            assert!(gate.accept_candidate(old.generation).is_err());
        }
        let current = candidate(&manager, generation).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(current.generation).unwrap();
        }
        assert_eq!(manager.snapshot().active_generation, generation);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn stale_open_is_discarded_and_latest_requests_coalesce() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let count = Arc::new(AtomicUsize::new(0));
        let backend_count = Arc::clone(&count);
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(move |generation, _, _| {
            if backend_count.fetch_add(1, Ordering::SeqCst) == 0 {
                started_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                if generation == 1 {
                    Err("stale error".into())
                } else {
                    Ok(opened("stale", false))
                }
            } else {
                Ok(opened("latest", false))
            }
        }))));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        manager.set_device(Some("first".into()));
        manager.set_device(Some("second".into()));
        let generation = manager.snapshot().request_generation;
        release_tx.send(()).unwrap();
        let latest = candidate(&manager, generation).await;
        assert_eq!(latest.resolved_device, "latest");
        assert_eq!(latest.generation, generation);
        assert_eq!(manager.snapshot().desired_device.as_deref(), Some("second"));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_requests_during_open_publish_and_open_the_authoritative_latest() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let opened_names = Arc::new(Mutex::new(Vec::new()));
        let backend_names = Arc::clone(&opened_names);
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(move |_, desired, _| {
            if desired.is_none() {
                started_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                return Err("initial open became stale".into());
            }
            let name = desired.unwrap();
            backend_names.lock().unwrap().push(name.clone());
            Ok(opened(&name, false))
        }))));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let manager = Arc::new(manager);
        let snapshots = manager.subscribe();
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();

        let mut setters = Vec::new();
        for index in 0..16 {
            let manager = Arc::clone(&manager);
            setters.push(std::thread::spawn(move || {
                manager.set_device(Some(format!("device-{index}")));
            }));
        }
        for setter in setters {
            setter.join().unwrap();
        }
        let requested = manager.snapshot();
        assert_eq!(snapshots.borrow().revision, requested.revision);
        let desired = requested.desired_device.clone().unwrap();
        release_tx.send(()).unwrap();

        let current = candidate(&manager, requested.request_generation).await;
        assert_eq!(current.generation, requested.request_generation);
        assert_eq!(current.desired_device.as_deref(), Some(desired.as_str()));
        assert_eq!(current.resolved_device, desired);
        assert_eq!(
            *opened_names.lock().unwrap(),
            std::slice::from_ref(&current.resolved_device)
        );

        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn failed_reconfiguration_keeps_the_accepted_output_active() {
        let backend = Arc::new(FakeBackend::new([
            Ok(opened("Speakers", false)),
            Err("selected and default outputs unavailable".into()),
        ]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let first = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }

        manager.set_device(Some("Headset".into()));
        let mut receiver = manager.subscribe();
        let failure_generation = manager.snapshot().request_generation;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager.snapshot();
                if snapshot.request_generation == failure_generation
                    && matches!(
                        snapshot.candidate_status,
                        Some(AudioOutputStatus::Failed(_))
                    )
                {
                    assert_eq!(snapshot.active_generation, first.generation);
                    assert_eq!(snapshot.active.unwrap().resolved_device, "Speakers");
                    break;
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .unwrap();

        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn tagged_error_from_retired_generation_does_not_invalidate_new_active_output() {
        let backend = Arc::new(FakeBackend::new([
            Ok(opened("Speakers", false)),
            Ok(opened("Headset", false)),
        ]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let first = candidate(&manager, 1).await;
        let retired_health = first.health.clone();
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(first.generation).unwrap();
        }
        manager.set_device(Some("Headset".into()));
        let generation = manager.snapshot().request_generation;
        let second = candidate(&manager, generation).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(second.generation).unwrap();
        }

        manager
            .report_health_error_and_wait(retired_health, "late retired stream error".into())
            .await;
        let snapshot = manager.snapshot();
        assert_eq!(snapshot.active_generation, second.generation);
        assert_eq!(snapshot.active.unwrap().resolved_device, "Headset");
        assert_eq!(snapshot.status, AudioOutputStatus::Stable);

        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn callback_during_open_invalidates_before_candidate_publication() {
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(move |_, _, errors| {
            let health = StreamHealth::new();
            assert!(report_stream_health_error(
                &errors,
                health.clone(),
                "open callback error".into()
            ));
            Ok(opened_with_health("Speakers", false, health))
        }))));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let mut receiver = manager.subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager.snapshot();
                if matches!(
                    snapshot.candidate_status,
                    Some(AudioOutputStatus::Failed(_))
                ) {
                    assert!(snapshot.candidate.is_none());
                    assert!(snapshot.active.is_none());
                    break;
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn ready_candidate_error_is_processed_and_cannot_be_accepted() {
        let backend = Arc::new(FakeBackend::new([Ok(opened("Speakers", false))]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let candidate = candidate(&manager, 1).await;
        manager
            .report_health_error_and_wait(candidate.health.clone(), "ready candidate failed".into())
            .await;
        {
            let mut gate = manager.selection_gate();
            assert!(gate.accept_candidate(candidate.generation).is_err());
        }
        let snapshot = manager.snapshot();
        assert!(snapshot.candidate.is_none());
        assert!(matches!(
            snapshot.candidate_status,
            Some(AudioOutputStatus::Failed(_))
        ));
        assert_eq!(snapshot.active_generation, 0);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn synchronous_invalidation_wins_before_actor_processes_callback_event() {
        let backend = Arc::new(FakeBackend::new([Ok(opened("Speakers", false))]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let candidate = candidate(&manager, 1).await;
        assert!(report_stream_health_error(
            &manager.error_tx,
            candidate.health.clone(),
            "callback before accept".into()
        ));
        {
            let mut gate = manager.selection_gate();
            assert!(gate.accept_candidate(candidate.generation).is_err());
        }
        let (ack, received) = oneshot::channel();
        // An ordered barrier verifies that the actor has consumed the callback.
        manager
            .error_tx
            .send(ErrorEvent {
                health: StreamHealth::new(),
                message: String::new(),
                ack: Some(ack),
            })
            .unwrap();
        received.await.unwrap();
        assert_eq!(manager.snapshot().active_generation, 0);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn active_stream_error_removes_candidate_and_cannot_be_accepted_again() {
        let backend = Arc::new(FakeBackend::new([
            Ok(opened("Speakers", false)),
            Err("recovery open failed".into()),
        ]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let candidate = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(candidate.generation).unwrap();
        }
        manager
            .report_health_error_and_wait(candidate.health.clone(), "active stream failed".into())
            .await;
        let generation = manager.snapshot().request_generation;
        let mut snapshots = manager.subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager.snapshot();
                if snapshot.request_generation == generation
                    && matches!(
                        snapshot.candidate_status,
                        Some(AudioOutputStatus::Failed(_))
                    )
                {
                    break;
                }
                snapshots.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        {
            let mut gate = manager.selection_gate();
            assert!(gate.accept_candidate(candidate.generation).is_err());
        }
        let snapshot = manager.snapshot();
        assert!(snapshot.active.is_none());
        assert!(snapshot.candidate.is_none());
        assert_eq!(snapshot.active_generation, 0);
        assert!(matches!(snapshot.status, AudioOutputStatus::Failed(_)));
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn callback_invalidated_inside_selection_gate_prevents_acceptance() {
        let backend = Arc::new(FakeBackend::new([Ok(opened("Speakers", false))]));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let candidate = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            assert!(report_stream_health_error(
                &manager.error_tx,
                candidate.health.clone(),
                "callback during guarded acceptance".into()
            ));
            assert!(gate.accept_candidate(candidate.generation).is_err());
        }
        let (ack, received) = oneshot::channel();
        manager
            .error_tx
            .send(ErrorEvent {
                health: StreamHealth::new(),
                message: String::new(),
                ack: Some(ack),
            })
            .unwrap();
        received.await.unwrap();
        assert_eq!(manager.snapshot().active_generation, 0);

        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn late_error_from_failed_selected_attempt_does_not_invalidate_fallback() {
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(move |_, _, errors| {
            // Rodio attempts configs with distinct callback tokens. The token
            // from an unsuccessful selected-device attempt is not the token
            // attached to the successful default-device stream.
            let selected_attempt_health = StreamHealth::new();
            assert!(report_stream_health_error(
                &errors,
                selected_attempt_health,
                "late selected attempt error".into()
            ));
            Ok(opened_with_health(
                "System Default",
                true,
                StreamHealth::new(),
            ))
        }))));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        let fallback = candidate(&manager, 1).await;
        {
            let mut gate = manager.selection_gate();
            gate.accept_candidate(fallback.generation).unwrap();
        }
        let (ack, received) = oneshot::channel();
        manager
            .error_tx
            .send(ErrorEvent {
                health: StreamHealth::new(),
                message: String::new(),
                ack: Some(ack),
            })
            .unwrap();
        received.await.unwrap();
        let snapshot = manager.snapshot();
        assert_eq!(snapshot.active_generation, fallback.generation);
        assert_eq!(snapshot.status, AudioOutputStatus::DegradedFallback);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn stale_open_success_cannot_publish_after_newer_request() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let count = Arc::new(AtomicUsize::new(0));
        let backend_count = Arc::clone(&count);
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(move |_, _, _| {
            if backend_count.fetch_add(1, Ordering::SeqCst) == 0 {
                started_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                Ok(opened("stale", false))
            } else {
                Ok(opened("current", false))
            }
        }))));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        manager.set_device(Some("new selection".into()));
        let generation = manager.snapshot().request_generation;
        release_tx.send(()).unwrap();
        let current = candidate(&manager, generation).await;
        assert_eq!(current.resolved_device, "current");
        assert_eq!(count.load(Ordering::SeqCst), 2);
        drop(manager);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn lease_is_retained_until_candidate_acceptance_and_shutdown_waits() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let backend = Arc::new(FakeFn(Mutex::new(Box::new(move |_, _, _| {
            started_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
            Ok(opened("Speakers", false))
        }))));
        let (manager, worker) = AudioManager::with_backend(Some(backend));
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();
        drop(manager);
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
    }
}
