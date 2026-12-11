use super::{ahead, assets, pitch, stems, Bus, Cues, Status, CONTROL_MASK};
use anyhow::{Context, Result};
use crossbeam_queue::ArrayQueue;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

const MAX_BLOCK: usize = 1_440;
// Pitch colors are deliberately slower than the percussion cue. A 750 ms
// cadence also leaves headroom for CPU inference.
const STEP: usize = 16_538;
const KIND_MASK: u64 = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub(super) enum Kind {
    None = 0,
    Pitch = 1,
    Stems = 2,
}

struct Chunk {
    control: u64,
    source: u64,
    at: Duration,
    contiguous: bool,
    len: usize,
    samples: [f32; MAX_BLOCK],
}

struct Note {
    control: u64,
    source: u64,
    at: Duration,
    class: u8,
    confidence: f32,
}

pub(super) struct PitchBus {
    queue: ArrayQueue<Chunk>,
    note: Mutex<Option<Note>>,
    thread: OnceLock<Thread>,
}

impl Default for PitchBus {
    fn default() -> Self {
        Self {
            queue: ArrayQueue::new(24),
            note: Mutex::new(None),
            thread: OnceLock::new(),
        }
    }
}

impl PitchBus {
    pub(super) fn wake(&self) {
        if let Some(worker) = self.thread.get() {
            worker.unpark();
        }
    }
    #[cfg(all(test, windows))]
    pub(super) fn has_note(&self) -> bool {
        self.note.lock().unwrap().is_some()
    }
    pub(super) fn forward(
        &self,
        control: u64,
        source: u64,
        at: Duration,
        contiguous: bool,
        samples: &[f32],
    ) {
        if samples.len() > MAX_BLOCK || self.queue.is_full() {
            return;
        }
        let mut chunk = Chunk {
            control,
            source,
            at,
            contiguous,
            len: samples.len(),
            samples: [0.0; MAX_BLOCK],
        };
        chunk.samples[..samples.len()].copy_from_slice(samples);
        if self.queue.push(chunk).is_ok() {
            self.wake();
        }
    }

    pub(super) fn enrich(&self, cues: &mut Cues, control: u64, source: u64, at: Duration) {
        let Ok(note) = self.note.try_lock() else {
            return;
        };
        let Some(note) = note.as_ref().filter(|note| {
            note.control == control
                && note.source == source
                && note.at <= at
                && at - note.at <= Duration::from_millis(1_050)
        }) else {
            return;
        };
        cues.pitch_class = Some(note.class);
        cues.harmony = cues.harmony.max(note.confidence * 0.65);
    }
}

pub(super) struct Controller {
    requested: Arc<AtomicU64>,
    thread: JoinHandle<()>,
    done: std::sync::mpsc::Receiver<()>,
}

impl Controller {
    pub(super) fn start(root: PathBuf, bus: Arc<Bus>, kind: Kind) -> Option<Self> {
        let requested = Arc::new(AtomicU64::new(kind as u64));
        let worker_flag = Arc::clone(&requested);
        let (finished, done) = std::sync::mpsc::channel();
        let thread = thread::Builder::new()
            .name("Bandmix reactive model".into())
            .spawn(move || {
                run(&root, &bus, &worker_flag);
                let _ = finished.send(());
            })
            .map_err(|error| {
                tracing::warn!(operation = "reactive_model_worker_unavailable", %error);
            })
            .ok()?;
        Some(Self {
            requested,
            thread,
            done,
        })
    }

    pub(super) fn configure(&self, kind: Kind) {
        let _ = self
            .requested
            .fetch_update(Ordering::Release, Ordering::Relaxed, |prev| {
                (prev & KIND_MASK != kind as u64)
                    .then_some(prev.wrapping_add(4) & !KIND_MASK | kind as u64)
            });
        self.thread.thread().unpark();
    }

    pub(super) fn retry(&self) {
        self.requested.fetch_add(4, Ordering::Release);
        self.thread.thread().unpark();
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // Downloads check the generation before publication. Don't block
        // playback or shutdown on an unresponsive remote server.
        let old = self.requested.load(Ordering::Relaxed);
        self.requested
            .store(u64::MAX ^ (old & KIND_MASK), Ordering::Release);
        self.thread.thread().unpark();
        if old & KIND_MASK == Kind::None as u64 {
            // On normal quit, give local cleanup a chance to finish, but never
            // make the exit wait for an outstanding HTTP or inference call.
            let _ = self.done.recv_timeout(Duration::from_millis(350));
        }
    }
}

fn run(root: &Path, bus: &Bus, requested: &AtomicU64) {
    let _ = bus.pitch.thread.set(thread::current());
    lower_priority();
    let mut generation = None;
    let mut model = None;
    let mut weights = None;
    let mut separation = None;
    let mut ahead = ahead::ReadAhead::default();
    let mut rolling = VecDeque::new();
    let mut input = Vec::new();
    let mut last = None;
    let mut since = 0;
    let mut cooldown_until = Instant::now();
    loop {
        let revision = requested.load(Ordering::Acquire);
        if revision & !KIND_MASK == !KIND_MASK {
            drop(model.take());
            drop(separation.take());
            if revision & KIND_MASK == KIND_MASK {
                if let Err(error) = assets::remove_model(root).and(stems::remove(root)) {
                    tracing::warn!(operation = "reactive_model_cleanup_failed", %error);
                }
            }
            return;
        }
        if generation != Some(revision) {
            generation = Some(revision);
            model = None;
            weights = None;
            separation = None;
            ahead = ahead::ReadAhead::default();
            rolling.clear();
            last = None;
            since = 0;
            *bus.pitch.note.lock().unwrap() = None;
            while bus.pitch.queue.pop().is_some() {}
            let kind = revision & KIND_MASK;
            let pitch_cleanup = if kind != Kind::Pitch as u64 {
                assets::remove_model(root)
            } else {
                Ok(())
            };
            let stem_cleanup = if kind != Kind::Stems as u64 {
                stems::remove(root)
            } else {
                Ok(())
            };
            if let Err(error) = pitch_cleanup.and(stem_cleanup) {
                tracing::warn!(operation = "reactive_model_cleanup_failed", %error);
                bus.status
                    .store(Status::CleanupFailed as u8, Ordering::Release);
                continue;
            }
            if kind == Kind::None as u64 {
                rolling = VecDeque::new();
                input = Vec::new();
                bus.status.store(Status::Idle as u8, Ordering::Release);
                continue;
            }
            bus.status.store(Status::Preparing as u8, Ordering::Release);
            let active = || requested.load(Ordering::Acquire) == revision;
            if kind == Kind::Stems as u64 {
                rolling = VecDeque::new();
                input = Vec::new();
                let result = stems::Separator::load(root, active);
                if !active() {
                    continue;
                }
                match result {
                    Ok(model) => {
                        separation = Some(model);
                        bus.status.store(Status::Cpu as u8, Ordering::Release);
                        tracing::info!(operation = "stem_model_ready", provider = "CPU");
                    }
                    Err(error) => {
                        if let Err(cleanup) = stems::remove(root) {
                            tracing::warn!(operation = "reactive_model_cleanup_failed", %cleanup);
                        }
                        fallback(bus, error);
                    }
                }
                continue;
            }
            let result = load(root, active);
            if !active() {
                continue;
            }
            match result {
                Ok((live, verified_weights)) => {
                    rolling.reserve(pitch::WINDOW);
                    input.reserve(pitch::WINDOW);
                    let provider = live.provider();
                    let status = match provider {
                        "CUDA" => Status::Cuda,
                        "DirectML" => Status::DirectMl,
                        _ => Status::Cpu,
                    };
                    bus.status.store(status as u8, Ordering::Release);
                    tracing::info!(operation = "reactive_model_ready", provider);
                    model = Some(live);
                    weights = Some(verified_weights);
                }
                Err(error) => fallback(bus, error),
            }
            continue;
        }

        if let Some(live) = &mut separation {
            ahead.tick(&bus.stems, live, || {
                requested.load(Ordering::Acquire) == revision
                    && bus.control.load(Ordering::Acquire) & (super::GATE_ACTIVE | CONTROL_MASK)
                        == super::GATE_ACTIVE | super::Mode::Stems as u64
            });
            thread::park();
            continue;
        }

        let Some(chunk) = bus.pitch.queue.pop() else {
            thread::park();
            continue;
        };
        let Some(live) = &mut model else { continue };
        let control = bus.control.load(Ordering::Acquire);
        if control != chunk.control || control & CONTROL_MASK != super::Mode::Enhanced as u64 {
            continue;
        }
        if !chunk.contiguous
            || !last.is_some_and(|(control, source, at): (_, _, Duration)| {
                let present = Duration::from_secs_f64(
                    chunk.len as f64 / f64::from(super::dsp::ANALYSIS_RATE),
                );
                control == chunk.control
                    && source == chunk.source
                    && chunk
                        .at
                        .checked_sub(at)
                        .is_some_and(|delta| delta.abs_diff(present) <= Duration::from_micros(150))
            })
        {
            rolling.clear();
            since = 0;
        }
        last = Some((chunk.control, chunk.source, chunk.at));
        for &sample in &chunk.samples[..chunk.len] {
            if rolling.len() == pitch::WINDOW {
                rolling.pop_front();
            }
            rolling.push_back(sample);
        }
        since += chunk.len;
        if rolling.len() < pitch::WINDOW || since < STEP || Instant::now() < cooldown_until {
            continue;
        }
        input.clear();
        input.extend(rolling.iter().copied());
        since = 0;
        let started = Instant::now();
        let result = live.analyze(&input);
        // A slow inference cannot lead to a burst of catch-up work. Sleep at
        // least as long as it took, even if more audio is already queued.
        cooldown_until = Instant::now() + started.elapsed();
        if requested.load(Ordering::Acquire) != revision
            || bus.control.load(Ordering::Acquire) != control
        {
            continue;
        }
        match result {
            Ok(note) => {
                *bus.pitch.note.lock().unwrap() = note.map(|(class, confidence)| Note {
                    control,
                    source: chunk.source,
                    at: chunk.at,
                    class,
                    confidence,
                });
            }
            Err(error) => {
                let recovering_gpu = live.provider() != "CPU";
                model = None;
                if recovering_gpu {
                    let recovery = weights.as_deref().and_then(|bytes| {
                        pitch::Pitch::load_cpu(bytes, None).inspect_err(|cpu_error| {
                            tracing::warn!(operation = "reactive_cpu_recovery_failed", %cpu_error);
                        }).ok()
                    });
                    if requested.load(Ordering::Acquire) != revision {
                        continue;
                    }
                    if let Some(cpu) = recovery {
                        *bus.pitch.note.lock().unwrap() = None;
                        model = Some(cpu);
                        bus.status.store(Status::Cpu as u8, Ordering::Release);
                        tracing::warn!(operation = "reactive_gpu_fallback_to_cpu", %error);
                        continue;
                    }
                }
                fallback(bus, error);
            }
        }
    }
}

fn lower_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // Windows' pseudo-handle is valid for the lifetime of this thread.
        if let Err(error) =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) }
        {
            tracing::debug!(operation = "reactive_worker_priority_unavailable", %error);
        }
    }
}

fn load(root: &Path, active: impl Fn() -> bool + Sync) -> Result<(pitch::Pitch, Vec<u8>)> {
    let model = assets::model(root, &active)?;
    anyhow::ensure!(active(), "Visualizer load cancelled");
    if super::runtime::has_external_runtime() {
        match pitch::Pitch::load(&model, None) {
            Ok(pitch) => return Ok((pitch, model)),
            Err(error) => tracing::warn!(operation = "reactive_external_runtime_failed", %error),
        }
    }
    let runtime = assets::runtime(root, &active)?;
    anyhow::ensure!(active(), "Visualizer load cancelled");
    let pitch = pitch::Pitch::load(&model, runtime.as_deref()).context("Loading Basic Pitch")?;
    Ok((pitch, model))
}

fn fallback(bus: &Bus, error: anyhow::Error) {
    *bus.pitch.note.lock().unwrap() = None;
    bus.status.store(Status::Fallback as u8, Ordering::Release);
    tracing::warn!(operation = "reactive_model_fallback", %error);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercise actual downloads, inference, and deletion in an isolated cache.
    #[test]
    #[ignore = "downloads pinned assets and uses native ONNX Runtime"]
    fn managed_pitch_assets_smoke() {
        let cache = tempfile::tempdir().unwrap();
        let weights = assets::model(cache.path(), || true).unwrap();
        let runtime = assets::runtime(cache.path(), || true).unwrap();
        let mut model = pitch::Pitch::load(&weights, runtime.as_deref()).unwrap();
        let rate = super::super::dsp::ANALYSIS_RATE;
        let input: Vec<f32> = (0..pitch::WINDOW)
            .map(|index| (index as f32 / rate as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.45)
            .collect();
        let mut timings = Vec::new();
        let mut result = None;
        for _ in 0..6 {
            let started = Instant::now();
            result = model.analyze(&input).unwrap();
            timings.push(started.elapsed().as_millis());
        }
        eprintln!(
            "provider={} pitch={result:?} inference_ms={timings:?}",
            model.provider()
        );
        assert_eq!(result.map(|(class, _)| class), Some(9));
        drop(model);
        assets::remove_model(cache.path()).unwrap();
        assert!(!cache.path().join("basic-pitch-v0.4.0.onnx").exists());
        // A loaded DLL can remain mapped across session drops on Windows.
        #[cfg(windows)]
        println!("reactive_smoke_cache={}", cache.keep().display());
    }
}
