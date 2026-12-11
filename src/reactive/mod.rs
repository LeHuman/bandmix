mod ahead;
mod assets;
mod dsp;
mod flash;
mod interpolate;
mod models;
mod pitch;
mod runtime;
#[cfg(test)]
mod stem_trial;
mod stems;
#[cfg(all(test, windows))]
mod windows_stem_test;

use crossbeam_queue::ArrayQueue;
use rodio::Source;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

pub(crate) use crate::settings::ReactiveMode as Mode;
pub(crate) use flash::FlashLimiter;
pub(crate) use interpolate::CueInterpolation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrumTick {
    Up,
    Down,
}

/// Visual reactive cues derived from streamed mono audio.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Cues {
    /// Independent normalized [0, 1] envelopes for low, mid, and high bands.
    pub bands: [f32; 3],
    /// Normalized [0, 1] observed transient/onset envelope (enhanced mode).
    pub onset: f32,
    /// Normalized [0, 1] rhythmic cadence/beat pulse when confident (enhanced mode).
    pub beat: f32,
    /// Normalized [0, 1] sub/punch bass envelope (enhanced mode).
    pub bass: f32,
    /// Normalized [0, 1] pitched/sustained harmonic salience (enhanced mode).
    pub harmony: f32,
    /// Dominant chroma pitch class 0..=11 (C=0 .. B=11) when harmonic salience is confident.
    pub pitch_class: Option<u8>,
    /// Model-derived activity in drums, bass, vocals, other order. `Some`
    /// includes silence; it must not be replaced by mix-derived cues.
    pub stems: Option<[f32; 4]>,
    /// A short, muted marker for an isolated drum attack, not a bright flash.
    pub drum_tick: Option<DrumTick>,
    /// Fast-decaying isolated drum attack strength for flash gating.
    pub drum_snap: Option<f32>,
    /// Unsmooothed, band-limited model RMS in drums, bass, vocals, other order.
    pub stem_rms: Option<[f32; 4]>,
    /// Fresh mix-derived beat pulse, even while stem cues drive the player.
    pub beat_meter: Option<f32>,
    /// Stems was requested but the current playback position has no estimate.
    pub stem_fallback: bool,
}

#[inline]
pub(crate) fn clamp_unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

const BLOCK_FRAMES: usize = 480;
const CONTROL_MASK: u64 = 3;
const CUE_HISTORY: usize = 48;
const GATE_ACTIVE: u64 = 1 << 2;
const STATE_MASK: u64 = CONTROL_MASK | GATE_ACTIVE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Status {
    Idle,
    Preparing,
    Cpu,
    Cuda,
    DirectMl,
    Fallback,
    CleanupFailed,
}

struct AudioBlock {
    control: u64,
    source: u64,
    start: Duration,
    end: Duration,
    sample_rate: u32,
    samples: [[f32; 2]; BLOCK_FRAMES],
}

#[derive(Clone, Copy)]
struct TimedCues {
    control: u64,
    source: u64,
    at: Duration,
    observed: Instant,
    cues: Cues,
}

pub(crate) struct Bus {
    control: AtomicU64,
    worker: OnceLock<Thread>,
    audio: ArrayQueue<AudioBlock>,
    cues: Mutex<VecDeque<TimedCues>>,
    status: AtomicU8,
    pitch: models::PitchBus,
    stems: ahead::Timeline,
    visual_delay_ms: AtomicI32,
}

impl Default for Bus {
    fn default() -> Self {
        Self {
            control: AtomicU64::new(0),
            worker: OnceLock::new(),
            audio: ArrayQueue::new(20),
            cues: Mutex::new(VecDeque::with_capacity(CUE_HISTORY)),
            status: AtomicU8::new(Status::Idle as u8),
            pitch: models::PitchBus::default(),
            stems: ahead::Timeline::default(),
            visual_delay_ms: AtomicI32::new(0),
        }
    }
}

impl Bus {
    pub(crate) fn set_visual_delay(&self, ms: i32) {
        use crate::settings::VISUAL_DELAY_LIMIT_MS;
        self.visual_delay_ms.store(
            ms.clamp(-VISUAL_DELAY_LIMIT_MS, VISUAL_DELAY_LIMIT_MS),
            Ordering::Relaxed,
        );
    }

    fn mix_cues(&self, source: u64, position: Duration, delay: i32) -> Cues {
        let control = self.control.load(Ordering::Acquire);
        if control & GATE_ACTIVE == 0 || control & CONTROL_MASK == 0 || control == u64::MAX {
            return Cues::default();
        }
        let Some(position) = shifted_position(position, delay.max(0)) else {
            return Cues::default();
        };
        let now = Instant::now();
        let max_age = Duration::from_millis(400 + u64::from(delay.max(0) as u32));
        self.cues
            .try_lock()
            .ok()
            .and_then(|history| {
                let latest = history
                    .iter()
                    .rev()
                    .find(|cue| cue.control == control && cue.source == source)?;
                if now.saturating_duration_since(latest.observed) > Duration::from_millis(400) {
                    return None;
                }
                history
                    .iter()
                    .rev()
                    .find(|cue| {
                        cue.control == control
                            && cue.source == source
                            && cue.at <= position
                            && position - cue.at <= Duration::from_millis(180)
                            && now.saturating_duration_since(cue.observed) <= max_age
                    })
                    .map(|cue| cue.cues)
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn cues(&self, source: u64, position: Duration) -> Cues {
        self.mix_cues(source, position, 0)
    }

    fn wake(&self) {
        if let Some(thread) = self.worker.get() {
            thread.unpark();
        }
    }

    pub(crate) fn set_playing(&self, playing: bool) {
        let mut control = self.control.load(Ordering::Relaxed);
        while control != u64::MAX && (control & GATE_ACTIVE != 0) != playing {
            let next = (control & !STATE_MASK).wrapping_add(8)
                | (control & CONTROL_MASK)
                | if playing { GATE_ACTIVE } else { 0 };
            match self.control.compare_exchange_weak(
                control,
                next,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if !playing && control & CONTROL_MASK != 0 {
                        self.wake();
                    }
                    return;
                }
                Err(actual) => control = actual,
            }
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        let control = self.control.load(Ordering::Relaxed);
        control != u64::MAX && control & CONTROL_MASK != 0
    }

    pub(crate) fn stems_enabled(&self) -> bool {
        let control = self.control.load(Ordering::Acquire);
        control != u64::MAX && control & CONTROL_MASK == Mode::Stems as u64
    }

    pub(crate) fn playback_cues(
        &self,
        source: u64,
        position: Duration,
        playing: bool,
        audio: Option<&crate::bandmix::stream::StemAudio>,
    ) -> Cues {
        self.set_playing(playing);
        let control = self.control.load(Ordering::Acquire);
        if control == u64::MAX {
            return Cues::default();
        }
        let delay = self.visual_delay_ms.load(Ordering::Relaxed);
        if control & CONTROL_MASK != Mode::Stems as u64 {
            return self.mix_cues(source, position, delay);
        }
        if !playing {
            self.stems.pause(source);
            return Cues::default();
        }
        let stems = self.stems.update(
            source,
            position,
            delay,
            audio,
            self.status.load(Ordering::Acquire) == Status::Cpu as u8,
            || self.control.load(Ordering::Acquire) == control,
        );
        self.pitch.wake();
        if self.control.load(Ordering::Acquire) != control {
            return Cues::default();
        }
        let mix = self.mix_cues(source, position, delay);
        compose_stem_cues(stems, mix)
    }

    fn set_mode(&self, mode: Mode) {
        let _ = self
            .control
            .fetch_update(Ordering::Release, Ordering::Relaxed, |control| {
                (control != u64::MAX).then_some(
                    (control & !STATE_MASK).wrapping_add(8) | (control & GATE_ACTIVE) | mode as u64,
                )
            });
    }

    fn model_ready(&self) -> bool {
        let status = self.status.load(Ordering::Acquire);
        [Status::Cpu, Status::Cuda, Status::DirectMl]
            .iter()
            .any(|ready| status == *ready as u8)
    }

    pub(crate) fn status(&self) -> &'static str {
        if self.stems_enabled() {
            return match self.status.load(Ordering::Acquire) {
                n if n == Status::Cpu as u8
                    && self.control.load(Ordering::Relaxed) & GATE_ACTIVE != 0
                    && self
                        .stems
                        .is_rendering_stems(self.visual_delay_ms.load(Ordering::Relaxed)) =>
                {
                    "active · CPU"
                }
                n if n == Status::Cpu as u8 => "ready · using mix",
                n if n == Status::Fallback as u8 => "unavailable · using mix",
                n if n == Status::CleanupFailed as u8 => "model cleanup failed · using mix",
                _ => "preparing · using mix",
            };
        }
        match self.status.load(Ordering::Acquire) {
            n if n == Status::Preparing as u8 => "preparing (bands active)",
            n if n == Status::Cpu as u8 => "ready · CPU",
            n if n == Status::Cuda as u8 => "ready · CUDA",
            n if n == Status::DirectMl as u8 => "ready · DirectML",
            n if n == Status::Fallback as u8 => "unavailable · using bands",
            n if n == Status::CleanupFailed as u8 => "could not remove model",
            _ => "",
        }
    }
}

// A positive delay displays earlier cues; negative advances only a reader
// that already has a time-aligned future window.
fn shifted_position(position: Duration, delay_ms: i32) -> Option<Duration> {
    let offset = Duration::from_millis(u64::from(delay_ms.unsigned_abs()));
    if delay_ms >= 0 {
        position.checked_sub(offset)
    } else {
        position.checked_add(offset)
    }
}

fn compose_stem_cues(stems: Option<ahead::StemFrame>, mix: Cues) -> Cues {
    match stems {
        Some(stems) => Cues {
            stems: Some(stems.activity),
            drum_tick: stems.drum_tick,
            drum_snap: Some(stems.drum_snap),
            stem_rms: Some(stems.rms),
            beat_meter: mix.beat_meter,
            ..Cues::default()
        },
        None => Cues {
            stem_fallback: true,
            ..mix
        },
    }
}

pub(crate) struct Controller {
    bus: Arc<Bus>,
    mode: Mode,
    worker: Option<JoinHandle<()>>,
    model: Option<models::Controller>,
}

impl Controller {
    pub(crate) fn new(bus: Arc<Bus>, initial: Mode) -> Self {
        // An old Enhanced session can leave a model behind if the app was
        // interrupted during cleanup. Only visit the cache when it exists.
        let model = (model_mode(initial) == models::Kind::None)
            .then(assets::root)
            .and_then(Result::ok)
            .filter(|path| assets::model_is_cached(path) || stems::cached(path))
            .and_then(|path| models::Controller::start(path, Arc::clone(&bus), models::Kind::None));
        let mut controller = Self {
            bus,
            mode: Mode::Off,
            worker: None,
            model,
        };
        controller.configure(initial);
        controller
    }

    pub(crate) fn configure(&mut self, mode: Mode) {
        if mode == self.mode {
            let status = self.bus.status.load(Ordering::Acquire);
            if status == Status::CleanupFailed as u8
                || (model_mode(mode) != models::Kind::None && status == Status::Fallback as u8)
            {
                match &self.model {
                    Some(model) => {
                        self.bus
                            .status
                            .store(Status::Preparing as u8, Ordering::Release);
                        model.retry();
                    }
                    None => self.start_model(model_mode(mode)),
                }
            }
            return;
        }
        if mode != Mode::Off && self.worker.is_none() {
            let bus = Arc::clone(&self.bus);
            match thread::Builder::new()
                .name("Bandmix audio analysis".into())
                .spawn(move || worker(bus))
            {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => {
                    tracing::warn!(operation = "reactive_worker_unavailable", %error);
                    self.bus
                        .status
                        .store(Status::Fallback as u8, Ordering::Release);
                    return;
                }
            }
        }
        let old = self.mode;
        self.mode = mode;
        if model_mode(mode) != models::Kind::None {
            self.bus
                .status
                .store(Status::Preparing as u8, Ordering::Release);
        }
        self.bus.set_mode(mode);
        if old == Mode::Stems {
            self.bus.stems.reset();
        }
        let kind = model_mode(mode);
        match &self.model {
            Some(model) => model.configure(kind),
            None if kind != models::Kind::None => self.start_model(kind),
            None => {}
        }
        self.bus.wake();
    }

    fn start_model(&mut self, kind: models::Kind) {
        self.bus
            .status
            .store(Status::Preparing as u8, Ordering::Release);
        self.model = assets::root()
            .ok()
            .and_then(|path| models::Controller::start(path, Arc::clone(&self.bus), kind));
        if self.model.is_none() {
            self.bus
                .status
                .store(Status::Fallback as u8, Ordering::Release);
        }
    }
}

fn model_mode(mode: Mode) -> models::Kind {
    match mode {
        Mode::Enhanced => models::Kind::Pitch,
        Mode::Stems => models::Kind::Stems,
        _ => models::Kind::None,
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.bus.control.store(u64::MAX, Ordering::Release);
        self.bus.stems.reset();
        self.bus.wake();
        drop(self.model.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn worker(bus: Arc<Bus>) {
    let _ = bus.worker.set(thread::current());
    let mut analyzer = dsp::Analyzer::new();
    let mut resampler = MonoResampler::default();
    let mut scratch = Vec::with_capacity(BLOCK_FRAMES * 3);
    let mut audio_enabled = false;
    let mut last = None;
    loop {
        let control = bus.control.load(Ordering::Acquire);
        if control == u64::MAX {
            return;
        }
        let enabled = control & GATE_ACTIVE != 0 && control & CONTROL_MASK != 0;
        if !enabled && audio_enabled {
            analyzer.reset();
            last = None;
            bus.cues.lock().unwrap().clear();
        }
        audio_enabled = enabled;
        let Some(block) = bus.audio.pop() else {
            thread::park();
            continue;
        };
        if block.control != control || control & GATE_ACTIVE == 0 {
            continue;
        }
        let contiguous = last.is_some_and(|(tag, source, end, rate): (_, _, Duration, _)| {
            tag == control
                && source == block.source
                && end.abs_diff(block.start) <= Duration::from_micros(50)
                && rate == block.sample_rate
        });
        if !contiguous {
            analyzer.reset();
            resampler = MonoResampler::default();
            bus.cues.lock().unwrap().clear();
        }
        last = Some((control, block.source, block.end, block.sample_rate));
        scratch.clear();
        const MAX_INPUT_RATE: u32 = 384_000;
        if !(8_000..=MAX_INPUT_RATE).contains(&block.sample_rate) {
            continue;
        }
        resampler.push(&block.samples, block.sample_rate, &mut scratch);
        let neural_pitch = control & CONTROL_MASK == Mode::Enhanced as u64 && bus.model_ready();
        let enhanced = neural_pitch || control & CONTROL_MASK == Mode::Stems as u64;
        if neural_pitch {
            bus.pitch
                .forward(block.control, block.source, block.end, contiguous, &scratch);
        }
        if let Some(cues) = analyzer.push(&scratch, enhanced) {
            let mut cues = cues;
            if neural_pitch {
                bus.pitch
                    .enrich(&mut cues, block.control, block.source, block.end);
            }
            if bus.control.load(Ordering::Acquire) != control {
                continue;
            }
            let mut history = bus.cues.lock().unwrap();
            if history.len() == CUE_HISTORY {
                history.pop_front();
            }
            history.push_back(TimedCues {
                control,
                source: block.source,
                at: block.end,
                observed: Instant::now(),
                cues,
            });
        }
    }
}

/// Box-average when reducing the sample rate. The phase accumulator gives a
/// stable output rate at non-integer ratios without a second decoder.
#[derive(Default)]
struct MonoResampler {
    phase: u32,
    sum: f32,
    count: u32,
}

impl MonoResampler {
    fn push(&mut self, samples: &[[f32; 2]], rate: u32, out: &mut Vec<f32>) {
        for [left, right] in samples {
            let mono = (left + right) * 0.5;
            let mut step = dsp::ANALYSIS_RATE;
            while step >= rate - self.phase {
                let weight = rate - self.phase;
                self.sum += mono * weight as f32;
                self.count += weight;
                out.push(self.sum / self.count as f32);
                step -= weight;
                *self = Self::default();
            }
            self.phase += step;
            self.sum += mono * step as f32;
            self.count += step;
        }
    }
}

pub(crate) struct TappedSource<S> {
    inner: S,
    bus: Arc<Bus>,
    source: Arc<AtomicU64>,
    start_at: Duration,
    control: u64,
    capture: bool,
    rate: u32,
    channels: u16,
    channel: u16,
    frame: u64,
    first_frame: u64,
    pos: usize,
    samples: [[f32; 2]; BLOCK_FRAMES],
}

impl<S: Source<Item = f32>> TappedSource<S> {
    pub(crate) fn new(inner: S, bus: Arc<Bus>, source: Arc<AtomicU64>, start_at: Duration) -> Self {
        let rate: u32 = inner.sample_rate().into();
        let channels: u16 = inner.channels().into();
        let control = bus.control.load(Ordering::Relaxed);
        Self {
            inner,
            bus,
            source,
            start_at,
            control,
            capture: false,
            rate,
            channels,
            channel: 0,
            frame: 0,
            first_frame: 0,
            pos: 0,
            samples: [[0.0; 2]; BLOCK_FRAMES],
        }
    }

    fn frame_position(&self, frame: u64) -> Duration {
        self.start_at + Duration::from_secs_f64(frame as f64 / f64::from(self.rate))
    }
}

impl<S: Source<Item = f32>> Iterator for TappedSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        // Control changes are sampled every 480 frames (10 ms at 48 kHz),
        // not on each scalar sample. Off does no PCM copy or queue work.
        if self.channel == 0 && self.frame.is_multiple_of(BLOCK_FRAMES as u64) {
            self.control = self.bus.control.load(Ordering::Relaxed);
            self.capture = self.control & GATE_ACTIVE != 0
                && self.control & CONTROL_MASK != 0
                && self.control != u64::MAX;
            self.pos = 0;
            self.first_frame = self.frame;
            let rate: u32 = self.inner.sample_rate().into();
            if rate != self.rate {
                self.start_at = self.frame_position(self.frame);
                self.rate = rate;
                self.frame = 0;
                self.first_frame = 0;
            }
            self.channels = self.inner.channels().into();
        }
        let sample = self.inner.next()?;
        if self.capture && self.channel < 2 {
            let safe = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.samples[self.pos][self.channel as usize] = safe;
            if self.channels == 1 {
                self.samples[self.pos][1] = safe;
            }
        }
        self.channel += 1;
        if self.channel == self.channels {
            self.channel = 0;
            self.frame += 1;
            if self.capture {
                self.pos += 1;
                if self.pos == BLOCK_FRAMES && !self.bus.audio.is_full() {
                    let block = AudioBlock {
                        control: self.control,
                        source: self.source.load(Ordering::Relaxed),
                        start: self.frame_position(self.first_frame),
                        end: self.frame_position(self.frame),
                        sample_rate: self.rate,
                        samples: self.samples,
                    };
                    if self.bus.audio.push(block).is_ok() {
                        self.bus.wake();
                    }
                }
            }
        }
        Some(sample)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<S: Source<Item = f32>> Source for TappedSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> std::num::NonZero<u16> {
        self.inner.channels()
    }
    fn sample_rate(&self) -> std::num::NonZero<u32> {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, position: Duration) -> Result<(), rodio::source::SeekError> {
        self.inner.try_seek(position)?;
        self.start_at = position;
        self.frame = 0;
        self.channel = 0;
        self.pos = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    #[test]
    fn tap_preserves_pcm_and_does_not_capture_when_off() {
        let bus = Arc::new(Bus::default());
        bus.set_playing(true);
        let samples: Vec<f32> = (0..BLOCK_FRAMES * 4).map(|i| (i as f32).sin()).collect();
        let source = SamplesBuffer::new(
            std::num::NonZero::new(2).unwrap(),
            std::num::NonZero::new(48_000).unwrap(),
            samples.clone(),
        );
        let tap = TappedSource::new(
            source,
            Arc::clone(&bus),
            Arc::new(AtomicU64::new(7)),
            Duration::ZERO,
        );
        assert_eq!(tap.collect::<Vec<_>>(), samples);
        assert!(bus.audio.is_empty());
    }

    #[test]
    fn full_analysis_queue_drops_visual_data_not_pcm() {
        let bus = Arc::new(Bus::default());
        bus.control
            .store(GATE_ACTIVE | Mode::Bands as u64, Ordering::Relaxed);
        let len = BLOCK_FRAMES * 2 * (bus.audio.capacity() + 2);
        let samples: Vec<f32> = (0..len).map(|i| (i as f32).sin()).collect();
        let source = SamplesBuffer::new(
            std::num::NonZero::new(2).unwrap(),
            std::num::NonZero::new(48_000).unwrap(),
            samples.clone(),
        );
        let start = Duration::from_secs(5);
        let mut tap =
            TappedSource::new(source, Arc::clone(&bus), Arc::new(AtomicU64::new(7)), start);
        assert_eq!(tap.by_ref().collect::<Vec<_>>(), samples);
        assert!(bus.audio.is_full());
        let block = bus.audio.pop().unwrap();
        assert_eq!(block.source, 7);
        assert_eq!(block.start, start);
        assert_eq!(block.end, start + Duration::from_millis(10));
        assert_eq!(block.samples[0], [samples[0], samples[1]]);
    }

    #[test]
    fn cues_reject_future_wrong_source_and_discontinuities() {
        let bus = Bus::default();
        let control = GATE_ACTIVE | Mode::Bands as u64;
        bus.control.store(control, Ordering::Relaxed);
        let at = Duration::from_secs(5);
        let cues = Cues {
            bands: [1.0; 3],
            ..Cues::default()
        };
        bus.cues.lock().unwrap().push_back(TimedCues {
            control,
            source: 7,
            at,
            observed: Instant::now(),
            cues,
        });
        assert_eq!(bus.cues(7, at), cues);
        assert_eq!(bus.cues(8, at), Cues::default());
        assert_eq!(bus.cues(7, at - Duration::from_millis(1)), Cues::default());
        assert_eq!(
            bus.cues(7, at + Duration::from_millis(181)),
            Cues::default()
        );
        bus.set_playing(false);
        bus.set_playing(true);
        assert_eq!(bus.cues(7, at), Cues::default());
    }

    #[test]
    fn cue_expires_when_playback_position_is_stalled() {
        let bus = Bus::default();
        let control = GATE_ACTIVE | Mode::Bands as u64;
        bus.control.store(control, Ordering::Relaxed);
        let at = Duration::from_secs(10);
        let cues = Cues {
            bands: [1.0; 3],
            ..Cues::default()
        };
        bus.cues.lock().unwrap().push_back(TimedCues {
            control,
            source: 1,
            at,
            observed: Instant::now() - Duration::from_millis(401),
            cues,
        });
        assert_eq!(bus.cues(1, at), Cues::default());
    }

    #[test]
    fn delay_selects_history_but_never_revives_a_stale_or_wrong_source() {
        let bus = Bus::default();
        bus.control
            .store(GATE_ACTIVE | Mode::Bands as u64, Ordering::Relaxed);
        let offset = Duration::from_millis(300);
        let at = Duration::from_secs(5);
        let cues = |value| Cues {
            bands: [value; 3],
            ..Cues::default()
        };
        let mut history = bus.cues.lock().unwrap();
        for (at, value, observed) in [
            (
                at - offset,
                0.3,
                Instant::now() - offset - Duration::from_millis(140),
            ),
            (at, 0.9, Instant::now()),
        ] {
            history.push_back(TimedCues {
                control: GATE_ACTIVE | Mode::Bands as u64,
                source: 1,
                at,
                observed,
                cues: cues(value),
            });
        }
        drop(history);
        bus.set_visual_delay(300);
        assert_eq!(bus.playback_cues(1, at, true, None), cues(0.3));
        assert_eq!(bus.playback_cues(2, at, true, None), Cues::default());
        bus.set_visual_delay(-300);
        assert_eq!(bus.playback_cues(1, at, true, None), cues(0.9));
        bus.set_visual_delay(300);
        bus.cues.lock().unwrap().back_mut().unwrap().observed =
            Instant::now() - Duration::from_millis(401);
        assert_eq!(bus.playback_cues(1, at, true, None), Cues::default());
    }

    #[test]
    fn resampling_does_not_drift_for_noninteger_ratios() {
        for rate in [8_000, 22_050, 44_100, 48_000, 96_000] {
            let mut out = Vec::new();
            let mut resampler = MonoResampler::default();
            for chunk in vec![[0.5; 2]; rate as usize].chunks(BLOCK_FRAMES) {
                resampler.push(chunk, rate, &mut out);
            }
            assert_eq!(out.len(), dsp::ANALYSIS_RATE as usize);
            assert!(out.iter().all(|&value| value == 0.5));
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "plays a quiet deterministic fixture through the real default device"]
    fn windows_playback_budget_fixture() {
        use rodio::{DeviceSinkBuilder, Player as Sink};

        let mode = match std::env::var("BANDMIX_TEST_REACTIVE_MODE").as_deref() {
            Ok("bands") => Mode::Bands,
            Ok("enhanced") => Mode::Enhanced,
            _ => Mode::Off,
        };
        let cache = tempfile::tempdir().unwrap();
        let bus = Arc::new(Bus::default());
        let mut controller = Controller {
            bus: Arc::clone(&bus),
            mode: Mode::Off,
            worker: None,
            model: (mode == Mode::Enhanced).then(|| {
                models::Controller::start(
                    cache.path().to_path_buf(),
                    Arc::clone(&bus),
                    models::Kind::Pitch,
                )
                .unwrap()
            }),
        };
        controller.configure(mode);
        if mode == Mode::Enhanced {
            let started = Instant::now();
            while !bus.model_ready() && started.elapsed() < Duration::from_secs(90) {
                assert_ne!(bus.status(), "unavailable · using bands");
                thread::sleep(Duration::from_millis(50));
            }
            assert!(bus.model_ready(), "{}", bus.status());
            println!("reactive_fixture_cache={}", cache.keep().display());
        }

        let output = DeviceSinkBuilder::from_default_device()
            .unwrap()
            .open_stream()
            .unwrap();
        let sink = Sink::connect_new(output.mixer());
        sink.set_volume(0.003);
        let rate = 48_000_u32;
        let fixture_seconds = 17_u32;
        let samples: Vec<f32> = (0..rate * fixture_seconds)
            .flat_map(|sample| {
                let t = sample as f32 / rate as f32;
                let phase = (t * 2.0).fract();
                let attack = (-phase * 27.0).exp();
                let bass = (std::f32::consts::TAU * t * 58.0).sin() * attack * 0.55;
                let tonal = (std::f32::consts::TAU * t * 440.0).sin() * 0.18;
                let click = (std::f32::consts::TAU * t * 3200.0).sin() * attack * 0.22;
                [bass + tonal + click; 2]
            })
            .collect();
        sink.pause();
        sink.append(TappedSource::new(
            SamplesBuffer::new(
                std::num::NonZero::new(2).unwrap(),
                std::num::NonZero::new(rate).unwrap(),
                samples,
            ),
            Arc::clone(&bus),
            Arc::new(AtomicU64::new(1)),
            Duration::ZERO,
        ));
        bus.set_playing(true);
        sink.play();
        let started = Instant::now();
        let mut frames = 0;
        let mut active_frames = 0;
        let mut beats = 0;
        let mut pitch = 0;
        let mut model_notes = 0;
        let mut longest_plateau = Duration::ZERO;
        let mut last_pos = Duration::ZERO;
        let mut last_move = Instant::now();
        let mut pause_checked = false;
        println!(
            "reactive_fixture_started mode={mode:?} status={}",
            bus.status()
        );
        while !sink.empty() && started.elapsed() < Duration::from_secs(23) {
            let position = sink.get_pos();
            if !pause_checked && position >= Duration::from_secs(6) {
                bus.set_playing(false);
                sink.pause();
                thread::sleep(Duration::from_millis(200));
                let paused_at = sink.get_pos();
                assert_eq!(bus.cues(1, paused_at), Cues::default());
                assert!(paused_at.abs_diff(position) < Duration::from_millis(140));
                bus.set_playing(true);
                sink.play();
                last_move = Instant::now();
                pause_checked = true;
            }
            if position != last_pos {
                last_pos = position;
                longest_plateau = longest_plateau.max(last_move.elapsed());
                last_move = Instant::now();
            }
            let cues = bus.cues(1, position);
            frames += 1;
            active_frames += usize::from(cues.bands.iter().any(|value| *value > 0.13));
            beats += usize::from(cues.beat > 0.45);
            pitch += usize::from(cues.pitch_class.is_some());
            model_notes += usize::from(bus.pitch.has_note());
            thread::sleep(Duration::from_millis(20));
        }
        assert!(sink.empty(), "fixture did not reach EOF");
        assert!(pause_checked);
        println!("reactive_fixture_complete mode={mode:?} frames={frames} active={active_frames} beat={beats} tonal={pitch} neural={model_notes} max_plateau_ms={} wall_ms={}",
            longest_plateau.as_millis(), started.elapsed().as_millis());
        assert!(
            started
                .elapsed()
                .abs_diff(Duration::from_secs(fixture_seconds.into()))
                < Duration::from_secs(1)
        );
        assert!(longest_plateau < Duration::from_millis(350));
        if mode == Mode::Off {
            assert_eq!(active_frames, 0);
        } else {
            assert!(active_frames > frames / 2, "missing live analyzer data");
        }
        if mode == Mode::Enhanced {
            assert!(
                beats > 0 && pitch > 0 && model_notes > 0,
                "missing rhythm, tonal, or neural cues"
            );
        }
    }
    #[test]
    fn stem_meters_preserve_mix_beat_without_leaking_into_stem_activity() {
        let mix = Cues {
            beat: 0.9,
            beat_meter: Some(0.9),
            bands: [1.0; 3],
            ..Cues::default()
        };
        let stem = ahead::StemFrame {
            activity: [0.0; 4],
            rms: [0.001; 4],
            drum_tick: Some(DrumTick::Up),
            drum_snap: 0.4,
        };
        let cues = compose_stem_cues(Some(stem), mix);
        assert_eq!(cues.beat_meter, Some(0.9));
        assert_eq!(cues.beat, 0.0);
        assert_eq!(cues.bands, [0.0; 3]);
        assert_eq!(cues.stem_rms, Some([0.001; 4]));
        assert_eq!(cues.stems, Some([0.0; 4]));
        assert_eq!(cues.drum_tick, Some(DrumTick::Up));
        assert_eq!(cues.drum_snap, Some(0.4));
        let fallback = compose_stem_cues(None, mix);
        assert!(fallback.stem_fallback);
        assert_eq!(fallback.stem_rms, None);
        assert_eq!(fallback.beat_meter, Some(0.9));
        assert_eq!(fallback.drum_tick, None);
        assert_eq!(fallback.drum_snap, None);
    }
}
