use crate::bandmix::stream::StemAudio;
use anyhow::{ensure, Context, Result};
use rodio::{source::UniformSourceIterator, Decoder, Source};
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::stems::{normalize_rms, Separator, FFT, FRAMES, HOP, RATE};
use super::DrumTick;

const INPUT: usize = (FRAMES - 1) * HOP + FFT;
const OVERLAP: usize = 64;
const STRIDE: u64 = ((FRAMES - OVERLAP) * HOP) as u64;
const COVERAGE_GRACE: Duration = Duration::from_secs(4);
const STALL: Duration = Duration::from_millis(400);
const COMPUTE_LEAD: Duration = Duration::from_secs(5);
const RESTART_BEHIND: Duration = Duration::from_secs(2);
const RESTART_AHEAD: Duration = Duration::from_secs(1);
const CLOCK_SETTLE: Duration = Duration::from_millis(75);
const DRUM_RETRIGGER_HOPS: usize = 3; // about 70 ms
const DRUM_HOLD_SAMPLES: u64 = 4 * HOP as u64; // about 93 ms
const DRUM_TICK_HOLD: Duration = Duration::from_millis(85);
const DRUM_ATTACK_LEVEL: f32 = 0.22;
const DRUM_FLUX_MULTIPLIER: f32 = 1.5;
const DRUM_FLUX_OFFSET: f32 = 0.8;
const DRUM_FLUX_WINDOW_HALF: usize = 8;

// Per ~23 ms model hop in drums, bass, vocals, other order.
// Vocals get the least smoothing so syllables remain visible.
const ATTACK: [f32; 4] = [0.90, 0.42, 0.97, 0.21];
const RELEASE: [f32; 4] = [0.40, 0.16, 0.83, 0.08];

type Activity = [f32; 4];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct StemFrame {
    pub activity: Activity,
    pub rms: Activity,
    pub drum_tick: Option<DrumTick>,
    pub drum_snap: f32,
}

impl StemFrame {
    fn blend(self, other: Self, t: f32) -> Self {
        Self {
            activity: blend(self.activity, other.activity, t),
            rms: blend(self.rms, other.rms, t),
            drum_tick: None,
            drum_snap: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DrumHit {
    sample: u64,
    snap: f32,
}

#[derive(Clone)]
struct Target {
    source: u64,
    position: Duration,
    initial_position: Duration,
    audio: Option<StemAudio>,
    last_move: Instant,
    played: Duration,
    consecutive_progress: Duration,
    model_at: Option<Duration>,
    first_stem: Option<Duration>,
    ticks: u64,
    stem_ticks: u64,
    warm_ticks: u64,
    warm_stem_ticks: u64,
    drum: DrumMarker,
}

#[derive(Clone, Default)]
struct DrumMarker {
    delay_ms: i32,
    last_sample: Option<u64>,
    last_hit: Option<DrumHit>,
    last_tick: Option<DrumTick>,
    active: Option<(u64, Instant, DrumTick, f32)>,
}

impl DrumMarker {
    fn update(
        &mut self,
        now: Instant,
        delay_ms: i32,
        sample: u64,
        hit: Option<DrumHit>,
    ) -> (Option<DrumTick>, f32) {
        if self.delay_ms != delay_ms {
            self.delay_ms = delay_ms;
            self.last_sample = None;
            self.last_hit = None;
            self.last_tick = None;
            self.active = None;
        }
        self.last_sample = Some(sample);
        if let Some(hit) = hit {
            let fresh = self.last_hit.is_none_or(|prev| {
                hit.sample.saturating_sub(prev.sample) >= (DRUM_RETRIGGER_HOPS * HOP) as u64
            });
            if fresh {
                let tick = match self.last_tick {
                    Some(DrumTick::Up) => DrumTick::Down,
                    _ => DrumTick::Up,
                };
                let until_sample = (hit.sample + DRUM_HOLD_SAMPLES).max(sample + (2 * HOP) as u64);
                self.last_hit = Some(hit);
                self.last_tick = Some(tick);
                self.active = Some((until_sample, now + DRUM_TICK_HOLD, tick, hit.snap));
            }
        }
        match self.active {
            Some((until_sample, until_time, tick, snap))
                if sample < until_sample && now < until_time =>
            {
                (Some(tick), snap)
            }
            _ => {
                self.active = None;
                (None, 0.0)
            }
        }
    }

    fn search_from(&self, sample: u64) -> u64 {
        let recent = sample.saturating_sub(DRUM_HOLD_SAMPLES);
        match self.last_sample {
            Some(prev) if sample > prev && sample - prev <= sample_index(STALL) => prev.min(recent),
            _ => recent,
        }
    }
}

struct Window {
    first: u64,
    last: u64,
    cues: Vec<StemFrame>,
    drum_hits: Vec<DrumHit>,
}

impl Window {
    fn latest_drum_hit(&self, from_sample: u64, sample: u64) -> Option<DrumHit> {
        if sample < self.first || sample >= self.last {
            return None;
        }
        let i = self.drum_hits.partition_point(|hit| hit.sample <= sample);
        self.drum_hits
            .get(i.checked_sub(1)?)
            .copied()
            .filter(|hit| hit.sample >= from_sample)
    }

    fn at(&self, sample: u64) -> Option<StemFrame> {
        if sample < self.first || sample >= self.last {
            return None;
        }
        let offset = sample.saturating_sub(self.first + (FFT / 2) as u64);
        let index = (offset / HOP as u64) as usize;
        let a = *self.cues.get(index.min(self.cues.len().checked_sub(1)?))?;
        let b = self.cues.get(index + 1).copied().unwrap_or(a);
        let t = (offset % HOP as u64) as f32 / HOP as f32;
        Some(a.blend(b, t))
    }
}

fn blend(a: Activity, b: Activity, t: f32) -> Activity {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

#[derive(Default)]
struct State {
    target: Option<Target>,
    audio: Option<StemAudio>,
    windows: [Option<Window>; 2],
}

#[derive(Default)]
pub(super) struct Timeline(Mutex<State>);

impl Timeline {
    /// Update the single latest request and read the matching timeline. The
    /// player never waits for the analysis worker, even if it is publishing.
    pub(super) fn update(
        &self,
        source: u64,
        position: Duration,
        visual_delay_ms: i32,
        audio: Option<&StemAudio>,
        ready: bool,
        current: impl FnOnce() -> bool,
    ) -> Option<StemFrame> {
        let now = Instant::now();
        let mut state = self.0.try_lock().ok()?;
        if !current() {
            return None;
        }
        if state
            .target
            .as_ref()
            .is_none_or(|target| target.source != source)
        {
            report(state.target.take());
            state.target = Some(Target {
                source,
                position,
                initial_position: position,
                audio: audio.cloned(),
                last_move: now,
                played: Duration::ZERO,
                consecutive_progress: Duration::ZERO,
                model_at: ready.then_some(Duration::ZERO),
                first_stem: None,
                ticks: 0,
                stem_ticks: 0,
                warm_ticks: 0,
                warm_stem_ticks: 0,
                drum: DrumMarker::default(),
            });
        }
        // Retain windows across a source re-commit only when playback selected
        // the exact same verified compressed file. A missing/new handle must
        // never expose old cues, regardless of track title or timestamps.
        if let Some(audio) = audio {
            if state.audio.as_ref() != Some(audio) {
                state.windows = [None, None];
                state.audio = Some(audio.clone());
                state.target.as_mut()?.drum = DrumMarker::default();
            }
        } else if state.audio.is_some() && state.target.as_ref().is_none_or(|t| t.audio.is_none()) {
            state.windows = [None, None];
            state.audio = None;
        }
        let State {
            target, windows, ..
        } = &mut *state;
        let target = target.as_mut()?;
        if target.audio.is_none() {
            target.audio = audio.cloned();
        }
        // Source identity also changes on successful seeks and output migration.
        // Don't count an unexpected jump as running playback time.
        if position != target.position {
            let delta = position.saturating_sub(target.position);
            if !delta.is_zero() && delta <= STALL && now.duration_since(target.last_move) <= STALL {
                target.played += delta;
                target.consecutive_progress += delta;
            } else {
                target.consecutive_progress = Duration::ZERO;
                target.drum = DrumMarker::default();
            }
            target.position = position;
            target.last_move = now;
        } else if now.duration_since(target.last_move) >= STALL {
            return None;
        }
        if ready && target.model_at.is_none() {
            target.model_at = Some(target.played);
        }
        let settled = target.consecutive_progress >= CLOCK_SETTLE;
        let cues = (ready && settled)
            .then(|| {
                super::shifted_position(position, visual_delay_ms).and_then(|position| {
                    let sample = sample_index(position);
                    let mut frame = at(windows, sample)?;
                    let from_sample = target.drum.search_from(sample);
                    let hit = windows
                        .iter()
                        .flatten()
                        .filter_map(|window| window.latest_drum_hit(from_sample, sample))
                        .max_by_key(|hit| hit.sample);
                    let (tick, snap) = target.drum.update(now, visual_delay_ms, sample, hit);
                    frame.drum_tick = tick;
                    frame.drum_snap = snap;
                    Some(frame)
                })
            })
            .flatten();
        target.ticks += 1;
        if cues.is_some() {
            target.stem_ticks += 1;
            if target.first_stem.is_none() {
                target.first_stem = Some(target.played);
                tracing::info!(
                    operation = "stem_first_cue",
                    source_id = source,
                    running_ms = target.played.as_millis() as u64,
                    position_ms = position.as_millis() as u64
                );
            }
        }
        if target
            .model_at
            .is_some_and(|at| target.played - at >= COVERAGE_GRACE)
        {
            target.warm_ticks += 1;
            target.warm_stem_ticks += u64::from(cues.is_some());
        }
        cues
    }

    fn target(&self) -> Option<Target> {
        self.0.lock().ok()?.target.clone()
    }

    fn is_current(&self, source: u64) -> bool {
        self.0
            .lock()
            .ok()
            .is_some_and(|state| state.target.as_ref().is_some_and(|t| t.source == source))
    }

    fn publish(&self, source: u64, window: Window) -> bool {
        if let Ok(mut state) = self.0.lock() {
            if let Some(target) = state
                .target
                .as_ref()
                .filter(|target| target.source == source)
            {
                tracing::debug!(
                    operation = "stem_window_published",
                    source_id = source,
                    start_sample = window.first,
                    end_sample = window.last,
                    player_sample = sample_index(target.position)
                );
                state.windows[0] = state.windows[1].take();
                state.windows[1] = Some(window);
                return true;
            }
        }
        false
    }

    pub(super) fn reset(&self) {
        if let Ok(mut state) = self.0.lock() {
            report(state.target.take());
            *state = State::default();
        }
    }

    pub(super) fn is_rendering_stems(&self, visual_delay_ms: i32) -> bool {
        self.0.try_lock().ok().is_some_and(|state| {
            state.target.as_ref().is_some_and(|target| {
                target.last_move.elapsed() < STALL
                    && target.consecutive_progress >= CLOCK_SETTLE
                    && super::shifted_position(target.position, visual_delay_ms).is_some_and(
                        |position| at(&state.windows, sample_index(position)).is_some(),
                    )
            })
        })
    }

    pub(super) fn pause(&self, source: u64) {
        if let Ok(mut state) = self.0.try_lock() {
            if state
                .target
                .as_ref()
                .is_some_and(|target| target.source != source)
            {
                report(state.target.take());
                return;
            }
            if let Some(target) = &mut state.target {
                target.drum = DrumMarker::default();
                target.last_move = Instant::now()
                    .checked_sub(STALL)
                    .unwrap_or_else(Instant::now);
            }
        }
    }

    #[cfg(all(test, windows))]
    pub(super) fn test_coverage(&self) -> (u64, u64, Option<Duration>) {
        self.0
            .lock()
            .unwrap()
            .target
            .as_ref()
            .map(|target| (target.warm_ticks, target.warm_stem_ticks, target.first_stem))
            .unwrap_or_default()
    }
}

fn report(target: Option<Target>) {
    if let Some(t) = target.filter(|t| t.ticks > 0) {
        tracing::info!(operation = "stem_coverage", source_id = t.source,
            start_position_ms = t.initial_position.as_millis() as u64,
            end_position_ms = t.position.as_millis() as u64,
            eligible_ticks = t.ticks, stem_selected_ticks = t.stem_ticks,
            fallback_ticks = t.ticks - t.stem_ticks,
            post_grace_eligible_ticks = t.warm_ticks, post_grace_stem_ticks = t.warm_stem_ticks,
            first_stem_gap_ms = ?t.first_stem.map(|gap| gap.as_millis() as u64),
            model_ready_at_ms = ?t.model_at.map(|at| at.as_millis() as u64));
    }
}

fn at(windows: &[Option<Window>; 2], sample: u64) -> Option<StemFrame> {
    let older = windows[0].as_ref().and_then(|w| w.at(sample));
    let newer = windows[1].as_ref().and_then(|w| w.at(sample));
    match (older, newer) {
        (Some(a), Some(b)) => {
            let end = windows[0].as_ref()?.last;
            let start = windows[1].as_ref()?.first;
            let t = sample.saturating_sub(start) as f32 / end.saturating_sub(start).max(1) as f32;
            Some(a.blend(b, t.clamp(0.0, 1.0)))
        }
        _ => newer.or(older),
    }
}

fn sample_index(position: Duration) -> u64 {
    (position.as_nanos() * u128::from(RATE) / 1_000_000_000).min(u128::from(u64::MAX)) as u64
}

fn restart_reader(first: u64, position: Duration, exhausted: bool) -> bool {
    // Just after a sink re-commit, its old elapsed position can be observed
    // before it starts counting the new source. Do not strand the new reader
    // at a future window when the next observation jumps back to the seek.
    // Healthy look-ahead intentionally places the reader up to COMPUTE_LEAD
    // ahead of the sink. Only a position outside that horizon is stale.
    sample_index(position.saturating_add(COMPUTE_LEAD + RESTART_AHEAD)) < first
        || (!exhausted
            && sample_index(position.saturating_sub(RESTART_BEHIND)) > first + INPUT as u64)
}

struct Reader {
    samples: UniformSourceIterator<Decoder<BufReader<File>>>,
    _audio: StemAudio,
    pcm: Vec<[f32; 2]>,
    source: u64,
    exhausted: bool,
    first: u64,
    window_consumed: bool,
}

impl Reader {
    fn open(target: &Target, audio: &StemAudio) -> Result<Option<Self>> {
        let Some(len) = audio.content_len() else {
            return Ok(None);
        };
        let mut file = audio.open().context("reopen verified analysis cache")?;
        file.seek(SeekFrom::Start(0))
            .context("rewind analysis cache")?;
        let mut decoder = Decoder::builder()
            .with_data(BufReader::new(file))
            .with_seekable(true)
            .with_byte_len(len)
            .build()
            .context("open buffered analysis decoder")?;
        let start = if target.position <= Duration::from_secs(3) {
            Duration::ZERO
        } else {
            target.position.saturating_sub(Duration::from_millis(500))
        };
        // Match the playback decoder's seek semantics. Adjacent windows never seek.
        if !start.is_zero() {
            decoder
                .try_seek(start)
                .map_err(|error| anyhow::anyhow!("seek buffered analysis decoder: {error}"))?;
        }
        Ok(Some(Self {
            samples: UniformSourceIterator::new(
                decoder,
                std::num::NonZero::new(2).unwrap(),
                std::num::NonZero::new(RATE).unwrap(),
            ),
            _audio: audio.clone(),
            pcm: Vec::with_capacity(INPUT),
            source: target.source,
            first: sample_index(start),
            exhausted: false,
            window_consumed: false,
        }))
    }

    fn step(&mut self, live: &mut Separator, active: &impl Fn() -> bool) -> Result<Option<Window>> {
        if self.window_consumed {
            if self.exhausted {
                return Ok(None);
            }
            self.pcm.drain(..STRIDE as usize);
            self.first += STRIDE;
            self.window_consumed = false;
        }
        while self.pcm.len() < INPUT && !self.exhausted {
            if self.pcm.len().is_multiple_of(4096) && !active() {
                return Ok(None);
            }
            match (self.samples.next(), self.samples.next()) {
                (Some(l), Some(r)) => self.pcm.push([l, r]),
                _ => self.exhausted = true,
            }
        }
        if self.pcm.is_empty() || !active() {
            ensure!(
                !self.pcm.is_empty() || !self.exhausted,
                "analysis decoder reached EOF without samples"
            );
            return Ok(None);
        }
        let started = Instant::now();
        let result = live.analyze(&self.pcm, active);
        if !active() {
            return Ok(None);
        }
        // A bad model window has no cues, but must not invalidate the decoder
        // for the entire song or cause retries at every playback tick.
        self.window_consumed = true;
        let analysis = match result {
            Ok(analysis) if analysis.rms.len() == FRAMES && analysis.drum_flux.len() == FRAMES => {
                analysis
            }
            Ok(_) => {
                tracing::warn!(
                    operation = "stem_window_rejected",
                    source_id = self.source,
                    start_sample = self.first,
                    "incomplete stem window"
                );
                return Ok(None);
            }
            Err(error) => {
                tracing::warn!(operation = "stem_window_rejected", source_id = self.source,
                    start_sample = self.first, %error);
                return Ok(None);
            }
        };
        let drum_hits = drum_hits(self.first, &analysis.rms, &analysis.drum_flux);
        let cues = make_frames(analysis.rms);
        tracing::debug!(
            operation = "stem_window_computed",
            source_id = self.source,
            start_sample = self.first,
            samples = self.pcm.len(),
            elapsed_ms = started.elapsed().as_millis() as u64
        );
        Ok(Some(Window {
            first: self.first,
            last: self.first + self.pcm.len() as u64,
            cues,
            drum_hits,
        }))
    }
}

fn local_median(slice: &[f32]) -> f32 {
    let mut buf = [0.0_f32; DRUM_FLUX_WINDOW_HALF * 2 + 1];
    let len = slice.len().min(buf.len());
    if len == 0 {
        return 0.0;
    }
    buf[..len].copy_from_slice(&slice[..len]);
    let (_, mid, _) = buf[..len].select_nth_unstable_by(len / 2, f32::total_cmp);
    *mid
}

fn drum_hits(first: u64, rms: &[Activity], drum_flux: &[f32]) -> Vec<DrumHit> {
    if rms.len() != drum_flux.len() || drum_flux.len() <= 2 {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut last = None;
    for i in 2..drum_flux.len() {
        let lo = i.saturating_sub(DRUM_FLUX_WINDOW_HALF).max(2);
        let hi = (i + DRUM_FLUX_WINDOW_HALF + 1).min(drum_flux.len());
        let med = local_median(&drum_flux[lo..hi]);
        let excess = drum_flux[i] - (DRUM_FLUX_MULTIPLIER * med + DRUM_FLUX_OFFSET);
        let is_peak = drum_flux[i] >= drum_flux[i - 1]
            && (i + 1 >= drum_flux.len() || drum_flux[i] >= drum_flux[i + 1]);
        let level = normalize_rms(rms[i][0]);
        if level >= DRUM_ATTACK_LEVEL
            && excess > 0.0
            && is_peak
            && last.is_none_or(|last| i - last >= DRUM_RETRIGGER_HOPS)
        {
            let snap = ((excess / 8.0) * 0.70 + level * 0.30).clamp(0.0, 1.0);
            hits.push(DrumHit {
                sample: first + (FFT / 2 + i * HOP) as u64,
                snap,
            });
            last = Some(i);
        }
    }
    hits
}

fn make_frames(rms: Vec<Activity>) -> Vec<StemFrame> {
    let mut previous = rms.first().copied().unwrap_or_default().map(normalize_rms);
    rms.into_iter()
        .map(|rms| {
            let activity = rms.map(normalize_rms);
            for i in 0..4 {
                let t = if activity[i] > previous[i] {
                    ATTACK[i]
                } else {
                    RELEASE[i]
                };
                previous[i] += t * (activity[i] - previous[i]);
            }
            StemFrame {
                activity: previous,
                rms,
                drum_tick: None,
                drum_snap: 0.0,
            }
        })
        .collect()
}

#[derive(Default)]
pub(super) struct ReadAhead {
    reader: Option<Reader>,
    failed_source: Option<u64>,
    stats: WindowStats,
}

#[derive(Default)]
struct WindowStats {
    source: Option<u64>,
    count: u64,
    superseded: u64,
    total: Duration,
    max: Duration,
    buffered_at: Option<Duration>,
}

impl Drop for WindowStats {
    fn drop(&mut self) {
        if let Some(source) = self.source {
            tracing::info!(operation = "stem_read_ahead", source_id = source,
                windows_computed = self.count, windows_superseded = self.superseded,
                compute_total_ms = self.total.as_millis() as u64,
                compute_max_ms = self.max.as_millis() as u64,
                buffer_ready_at_ms = ?self.buffered_at.map(|at| at.as_millis() as u64));
        }
    }
}

impl ReadAhead {
    /// Compute at most one window. If there is no work the enclosing
    /// lifecycle thread parks until the next observation or settings change.
    pub(super) fn tick(
        &mut self,
        timeline: &Timeline,
        live: &mut Separator,
        enabled: impl Fn() -> bool,
    ) {
        let Some(target) = timeline.target() else {
            self.reader = None;
            self.stats = WindowStats::default();
            return;
        };
        if self.stats.source != Some(target.source) {
            self.reader = None;
            self.stats = WindowStats {
                source: Some(target.source),
                ..WindowStats::default()
            };
        }
        if self.failed_source == Some(target.source)
            || !enabled()
            || target.last_move.elapsed() >= STALL
            || (self.reader.is_none() && target.consecutive_progress < CLOCK_SETTLE)
        {
            return;
        }
        let active = || enabled() && timeline.is_current(target.source);
        let result = self.compute(timeline, live, &target, &active);
        if let Err(error) = result {
            if active() {
                self.failed_source = Some(target.source);
                self.reader = None;
                tracing::warn!(operation = "stem_source_fallback", source_id = target.source, %error);
            }
        }
    }

    fn compute(
        &mut self,
        timeline: &Timeline,
        live: &mut Separator,
        target: &Target,
        active: &impl Fn() -> bool,
    ) -> Result<()> {
        if self
            .reader
            .as_ref()
            .is_some_and(|reader| restart_reader(reader.first, target.position, reader.exhausted))
        {
            self.reader = None;
        }
        if self.reader.is_none() {
            if let Some(audio) = target.audio.as_ref() {
                self.reader = Reader::open(target, audio)?;
            }
        }
        let Some(reader) = &mut self.reader else {
            return Ok(());
        };
        if self.stats.buffered_at.is_none() {
            self.stats.buffered_at = Some(target.played);
        }
        if reader.window_consumed
            && sample_index(target.position.saturating_add(COMPUTE_LEAD)) < reader.first + STRIDE
        {
            return Ok(());
        }
        let started = Instant::now();
        let result = reader.step(live, active);
        if !active() {
            self.stats.superseded += 1;
        }
        if let Some(window) = result? {
            let elapsed = started.elapsed();
            self.stats.count += 1;
            self.stats.total += elapsed;
            self.stats.max = self.stats.max.max(elapsed);
            if active() && !timeline.publish(target.source, window) {
                self.stats.superseded += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(level: f32) -> StemFrame {
        StemFrame {
            activity: [level; 4],
            rms: [level * 0.5; 4],
            drum_tick: None,
            drum_snap: 0.0,
        }
    }

    #[test]
    fn rapid_moderate_drum_attacks_survive_sampling_with_a_visual_offset() {
        let mut rms = vec![[0.05, 0.5, 0.5, 0.5]; 40];
        let mut flux = vec![0.2_f32; 40];
        for i in [5, 9, 13] {
            rms[i][0] = 0.055;
            flux[i] = 5.5;
        }
        let hit_samples = drum_hits(0, &rms, &flux);
        assert_eq!(
            hit_samples.iter().map(|hit| hit.sample).collect::<Vec<_>>(),
            [5, 9, 13].map(|i| (FFT / 2 + i * HOP) as u64)
        );
        assert!(drum_hits(0, &[[0.6; 4]; 20], &[0.4; 20]).is_empty());
        assert!(drum_hits(0, &[[0.0, 0.6, 0.8, 0.9]; 20], &flux[..20]).is_empty());

        let timeline = Timeline::default();
        let tick = |source, ms, delay| {
            timeline.update(source, Duration::from_millis(ms), delay, None, true, || {
                true
            })
        };
        assert_eq!(tick(1, 0, 50), None);
        assert!(timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: make_frames(rms),
                drum_hits: hit_samples,
            }
        ));
        assert_eq!(tick(1, 200, 50).unwrap().drum_tick, None);
        for (ms, expected) in [
            (250, DrumTick::Up),
            (300, DrumTick::Up),
            (350, DrumTick::Down),
            (400, DrumTick::Up),
        ] {
            assert_eq!(tick(1, ms, 50).unwrap().drum_tick, Some(expected));
        }
        assert_eq!(tick(1, 500, 50).unwrap().drum_tick, None);
        assert_eq!(tick(2, 250, 50), None);
    }

    #[test]
    fn coarse_position_jumps_do_not_skip_over_drum_hits() {
        let mut marker = DrumMarker::default();
        let now = Instant::now();
        let hit = |hop: usize| DrumHit {
            sample: (FFT / 2 + hop * HOP) as u64,
            snap: 0.7,
        };
        assert_eq!(marker.update(now, 0, 0, None), (None, 0.0));
        // Jump straight past the hit at hop 4 into hop 12: search_from(hop 12)
        // starts at hop 0, so the hit is still captured.
        assert_eq!(marker.search_from((12 * HOP) as u64), 0);
        let (tick, snap) = marker.update(now, 0, (12 * HOP) as u64, Some(hit(4)));
        assert_eq!(tick, Some(DrumTick::Up));
        assert_eq!(snap, 0.7);
    }

    #[test]
    fn overlapping_windows_do_not_toggle_the_same_attack_twice() {
        let mut marker = DrumMarker::default();
        let now = Instant::now();
        let hit = |hop: usize| DrumHit {
            sample: (hop * HOP) as u64,
            snap: 0.6,
        };
        assert_eq!(
            marker.update(now, 0, (4 * HOP) as u64, Some(hit(4))),
            (Some(DrumTick::Up), 0.6)
        );
        assert_eq!(
            marker.update(now, 0, (5 * HOP) as u64, Some(hit(5))),
            (Some(DrumTick::Up), 0.6)
        );
        assert_eq!(marker.update(now, 0, (9 * HOP) as u64, None), (None, 0.0));
        assert_eq!(
            marker.update(now, 0, (9 * HOP) as u64, Some(hit(8))),
            (Some(DrumTick::Down), 0.6)
        );
        assert_eq!(
            marker.update(now, 50, (9 * HOP) as u64, Some(hit(8))),
            (Some(DrumTick::Up), 0.6)
        );
    }

    #[test]
    fn rms_remains_raw_below_visual_gate_and_during_envelope_decay() {
        let frames = make_frames(vec![[0.1, 0.001, 0.0, 0.2], [0.0; 4]]);
        assert_eq!(frames[0].rms, [0.1, 0.001, 0.0, 0.2]);
        assert_eq!(frames[0].activity[1], 0.0);
        assert_eq!(frames[1].rms, [0.0; 4]);
        assert!(frames[1].activity[0] > 0.0);
    }

    #[test]
    fn vocals_react_fastest_while_bass_and_other_stay_smooth() {
        let frames = make_frames(vec![[0.0; 4], [0.4; 4], [0.0; 4]]);
        let attack = frames[1].activity;
        let retained: Activity = std::array::from_fn(|i| frames[2].activity[i] / attack[i]);
        let fastest_first = [2, 0, 1, 3];
        for pair in fastest_first.windows(2) {
            assert!(attack[pair[0]] > attack[pair[1]]);
            assert!(retained[pair[0]] < retained[pair[1]]);
        }
        assert_eq!(frames[1].rms, [0.4; 4]);
        assert_eq!(frames[2].rms, [0.0; 4]);
    }

    #[test]
    fn restart_reader_if_new_sink_position_jumps_back_from_stale_elapsed_time() {
        assert!(restart_reader(
            sample_index(Duration::from_secs(102)),
            Duration::from_secs(63),
            false
        ));
        assert!(restart_reader(
            sample_index(Duration::from_secs(102)),
            Duration::from_secs(63),
            true
        ));
        assert!(!restart_reader(
            sample_index(Duration::from_secs(72)),
            Duration::from_secs(67),
            false
        ));
        assert!(!restart_reader(
            sample_index(Duration::from_secs(63)),
            Duration::from_secs(68),
            false
        ));
        assert!(restart_reader(
            sample_index(Duration::from_secs(63)),
            Duration::from_secs(100),
            false
        ));
    }

    #[test]
    fn reader_decodes_an_independent_verified_wave_after_original_writer_reached_eof() {
        let frames = RATE * 5;
        let payload = frames * 4;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + payload).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 0, 2, 0]);
        bytes.extend_from_slice(&RATE.to_le_bytes());
        bytes.extend_from_slice(&(RATE * 4).to_le_bytes());
        bytes.extend_from_slice(&[4, 0, 16, 0]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&payload.to_le_bytes());
        for _ in 0..frames {
            bytes.extend_from_slice(&12_000_i16.to_le_bytes());
            bytes.extend_from_slice(&(-8_000_i16).to_le_bytes());
        }
        let audio = StemAudio::from_completed_fixture(&bytes).unwrap();
        let timeline = Timeline::default();
        let _ = timeline.update(1, Duration::from_secs(4), 0, Some(&audio), true, || true);
        let target = timeline.target().unwrap();
        let mut reader = Reader::open(&target, &audio).unwrap().unwrap();
        assert_eq!(reader.first, u64::from(RATE) * 7 / 2);
        let l = reader.samples.next().unwrap();
        let r = reader.samples.next().unwrap();
        assert!(l > 0.33 && r < -0.20, "unexpected stereo samples {l} {r}");

        let _ = timeline.update(2, Duration::from_secs(2), 0, None, true, || true);
        let _ = timeline.update(2, Duration::from_secs(2), 0, Some(&audio), true, || true);
        let target = timeline.target().unwrap();
        assert!(target.audio.is_some());
        let reader = Reader::open(&target, &audio).unwrap().unwrap();
        assert_eq!(
            reader.first, 0,
            "an ordinary startup should decode sequentially"
        );
    }

    #[test]
    fn centered_cues_blend_in_overlap_and_exclude_unbacked_positions() {
        let older = Window {
            first: 0,
            last: 6 * HOP as u64,
            cues: vec![frame(0.2); 6],
            drum_hits: Vec::new(),
        };
        let newer = Window {
            first: 4 * HOP as u64,
            last: 10 * HOP as u64,
            cues: vec![frame(0.8); 6],
            drum_hits: Vec::new(),
        };
        let windows = [Some(older), Some(newer)];
        assert_eq!(at(&windows, 0), Some(frame(0.2)));
        let mixed = at(&windows, 5 * HOP as u64).unwrap();
        assert!(mixed.activity.iter().all(|x| (x - 0.5).abs() < 1e-6));
        assert!(mixed.rms.iter().all(|x| (x - 0.25).abs() < 1e-6));
        assert_eq!(at(&windows, 7 * HOP as u64), Some(frame(0.8)));
        assert_eq!(at(&windows, 10 * HOP as u64), None);
    }

    #[test]
    fn signed_offset_selects_a_different_stem_frame_without_changing_playback_position() {
        let timeline = Timeline::default();
        let tick = |position, delay| timeline.update(1, position, delay, None, true, || true);
        let at = |ms| Duration::from_millis(ms);
        assert_eq!(tick(at(100), 500), None);
        assert!(timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: (0..45).map(|i| frame(i as f32 / 45.0)).collect(),
                drum_hits: Vec::new(),
            }
        ));
        let baseline = tick(at(200), 0).unwrap();
        assert!(tick(at(200), -100).unwrap().rms[0] > baseline.rms[0]);
        assert!(tick(at(200), 100).unwrap().rms[0] < baseline.rms[0]);
        assert_eq!(tick(at(200), 500), None);
        assert_eq!(timeline.target().unwrap().position, at(200));
    }

    #[test]
    fn quiet_real_window_is_not_fallback_and_old_sources_are_rejected() {
        let timeline = Timeline::default();
        let now = Duration::from_millis(100);
        assert_eq!(timeline.update(1, now, 0, None, true, || true), None);
        timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: vec![frame(0.0); 45],
                drum_hits: Vec::new(),
            },
        );
        assert_eq!(
            timeline.update(1, now + CLOCK_SETTLE, 0, None, true, || true),
            Some(frame(0.0))
        );
        assert_eq!(timeline.update(2, now, 0, None, true, || true), None);
        timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: vec![frame(1.0); 45],
                drum_hits: Vec::new(),
            },
        );
        assert_eq!(timeline.update(2, now, 0, None, true, || true), None);
    }

    #[test]
    fn recommit_reuses_cues_only_for_the_same_verified_file_and_position() {
        let timeline = Timeline::default();
        let original = StemAudio::from_completed_fixture(b"same file").unwrap();
        let different = StemAudio::from_completed_fixture(b"same file").unwrap();
        let pos = Duration::from_millis(250);
        let tick = |id, at, audio| timeline.update(id, at, 0, audio, true, || true);
        assert_eq!(tick(1, pos, Some(&original)), None);
        assert!(timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: vec![frame(0.6); 45],
                drum_hits: Vec::new(),
            }
        ));
        timeline.pause(2);
        assert_eq!(tick(2, pos, Some(&original)), None);
        assert_eq!(
            tick(2, pos + CLOCK_SETTLE, Some(&original)),
            Some(frame(0.6))
        );
        assert_eq!(tick(2, Duration::from_secs(2), Some(&original)), None);
        assert!(!timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: vec![frame(1.0); 45],
                drum_hits: Vec::new(),
            }
        ));
        assert_eq!(tick(3, pos, Some(&different)), None);
    }

    #[test]
    fn paused_or_stalled_playback_does_not_reuse_bright_precomputed_cues() {
        let timeline = Timeline::default();
        let at = Duration::from_millis(200);
        let _ = timeline.update(1, at, 0, None, true, || true);
        assert!(timeline.publish(
            1,
            Window {
                first: 0,
                last: RATE.into(),
                cues: vec![frame(0.7); 45],
                drum_hits: Vec::new(),
            }
        ));
        assert_eq!(
            timeline.update(1, at + CLOCK_SETTLE, 0, None, true, || true),
            Some(frame(0.7))
        );
        assert!(timeline.is_rendering_stems(0));
        timeline.pause(1);
        assert!(!timeline.is_rendering_stems(0));
        assert_eq!(
            timeline.update(1, at + CLOCK_SETTLE, 0, None, true, || true),
            None
        );
        assert_eq!(
            timeline.update(1, at + CLOCK_SETTLE * 2, 0, None, true, || true),
            None
        );
        assert_eq!(
            timeline.update(1, at + CLOCK_SETTLE * 3, 0, None, true, || true),
            Some(frame(0.7))
        );
        assert_eq!(timeline.update(1, at, 0, None, true, || false), None);
    }
}
