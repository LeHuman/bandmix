use super::{clamp_unit, Cues};
use realfft::{num_complex::Complex, RealFftPlanner, RealToComplex};
use std::f32::consts::PI;
use std::sync::Arc;

/// Sample rate expected by [`Analyzer::push`] (normalized mono f32 PCM).
pub(super) const ANALYSIS_RATE: u32 = 22_050;

const FFT_SIZE: usize = 2048;
const HOP_SIZE: usize = 512;
const SPECTRUM_LEN: usize = FFT_SIZE / 2 + 1;

const FRAME_DT: f32 = HOP_SIZE as f32 / ANALYSIS_RATE as f32;

// Frequency bin bounds at 22_050 Hz / 2048 = 10.7666 Hz per bin.
const LOW_BIN_START: usize = 2; // ~21.5 Hz
const LOW_BIN_END: usize = 23; // ~247.6 Hz
const MID_BIN_START: usize = 24; // ~258.4 Hz
const MID_BIN_END: usize = 232; // ~2497.9 Hz
const HIGH_BIN_START: usize = 233; // ~2508.6 Hz
const HIGH_BIN_END: usize = 975; // ~10497.4 Hz

const BASS_BIN_START: usize = 2; // ~21.5 Hz
const BASS_BIN_END: usize = 13; // ~140.0 Hz

const FLUX_BIN_START: usize = 2; // ~21.5 Hz
const FLUX_BIN_END: usize = 743; // ~8000 Hz

const CHROMA_BIN_START: usize = 6; // ~64.6 Hz
const CHROMA_BIN_END: usize = 186; // ~2002.6 Hz

const SILENCE_OPEN_RMS: f32 = 8.0e-4;
const SILENCE_CLOSE_RMS: f32 = 4.0e-4;
const BAND_ABS_FLOOR_RMS: f32 = 6.0e-4;
const MIN_BAND_SPAN: f32 = 0.05;

const ONSET_MEDIAN_LEN: usize = 17;
const ODF_HISTORY_LEN: usize = 192;
const TEMPO_LAG_MIN: usize = 14; // ~184.6 BPM
const TEMPO_LAG_MAX: usize = 45; // ~57.4 BPM

#[derive(Debug, Clone)]
struct BandTracker {
    floor: f32,
    peak: f32,
    env: f32,
    prev_level: f32,
}

impl Default for BandTracker {
    fn default() -> Self {
        Self {
            floor: 0.0,
            peak: MIN_BAND_SPAN,
            env: 0.0,
            prev_level: 0.0,
        }
    }
}

impl BandTracker {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn update(&mut self, band_rms: f32, band_flux: f32, gate_open: bool) -> f32 {
        let gated_rms = if gate_open && band_rms >= BAND_ABS_FLOOR_RMS {
            band_rms
        } else {
            0.0
        };
        let level = if gated_rms > 0.0 {
            gated_rms.powf(0.55)
        } else {
            0.0
        };

        let alpha_floor_down = exp_coeff(FRAME_DT, 0.15);
        let alpha_floor_up = exp_coeff(FRAME_DT, 8.0);
        let alpha_peak_down = exp_coeff(FRAME_DT, 2.0);

        if gated_rms > 0.0 {
            if level > self.peak {
                self.peak = level;
            } else {
                let target_peak = (self.floor + MIN_BAND_SPAN).max(MIN_BAND_SPAN);
                self.peak += alpha_peak_down * (target_peak - self.peak);
            }

            if level < self.floor {
                self.floor += alpha_floor_down * (level - self.floor);
            } else {
                let floor_cap = 0.55 * self.peak;
                self.floor += alpha_floor_up * (level.min(floor_cap) - self.floor);
            }
        } else {
            self.peak += alpha_peak_down * (MIN_BAND_SPAN - self.peak);
            self.floor += alpha_floor_down * (0.0 - self.floor);
        }

        let span = (self.peak - self.floor).max(MIN_BAND_SPAN);
        let target = if gated_rms > 0.0 {
            let thresholded = (level - self.floor - 0.05 * span).max(0.0);
            let sustained = (thresholded / (0.95 * span)).clamp(0.0, 1.0);
            let level_delta = (level - self.prev_level).max(0.0);
            let transient =
                ((band_flux + 1.5 * level_delta) / (0.35 * span + 0.02)).clamp(0.0, 1.0);
            sustained.max(transient * 0.90).clamp(0.0, 1.0)
        } else {
            0.0
        };

        self.prev_level = level;

        let alpha_env = if target > self.env {
            exp_coeff(FRAME_DT, 0.015)
        } else {
            exp_coeff(FRAME_DT, 0.14)
        };
        self.env += alpha_env * (target - self.env);
        if target == 0.0 && self.env < 1.0e-4 {
            self.env = 0.0;
        }
        clamp_unit(self.env)
    }
}

/// Bounded streaming audio DSP analyzer operating on 22,050 Hz mono PCM.
pub(super) struct Analyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    power_scale_ac: f32,
    power_scale_edge: f32,

    fft_input: Vec<f32>,
    fft_output: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,

    ring: [f32; FFT_SIZE],
    ring_pos: usize,
    primed: usize,
    hop_accum: usize,

    dc_prev_x: f32,
    dc_prev_y: f32,
    gate_open: bool,

    power: [f32; SPECTRUM_LEN],
    mag: [f32; SPECTRUM_LEN],
    prev_mag: [f32; SPECTRUM_LEN],
    prev_log_mag: [f32; SPECTRUM_LEN],

    bands: [BandTracker; 3],
    bass: BandTracker,

    flux_history: [f32; ONSET_MEDIAN_LEN],
    flux_pos: usize,
    flux_filled: usize,
    flux_peak: f32,
    onset_env: f32,

    odf_history: [f32; ODF_HISTORY_LEN],
    odf_pos: usize,
    odf_filled: usize,
    prev_onset_raw: f32,
    silent_frames: usize,
    beat_confidence: f32,
    beat_period: f32,
    beat_phase: f32,
    beat_env: f32,

    chroma_env: [f32; 12],
    harmony_env: f32,
    last_pitch_class: Option<u8>,

    last_enhanced: bool,
}

impl Analyzer {
    /// Create a new streaming analyzer with a preplanned real FFT.
    pub(super) fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let fft_input = fft.make_input_vec();
        let fft_output = fft.make_output_vec();
        let fft_scratch = fft.make_scratch_vec();

        let mut window = Vec::with_capacity(FFT_SIZE);
        let mut win_sq_sum = 0.0_f32;
        for i in 0..FFT_SIZE {
            let w = 0.5 * (1.0 - (2.0 * PI * i as f32 / FFT_SIZE as f32).cos());
            win_sq_sum += w * w;
            window.push(w);
        }

        let norm = 1.0 / (FFT_SIZE as f32 * win_sq_sum);
        Self {
            fft,
            window,
            power_scale_ac: 2.0 * norm,
            power_scale_edge: norm,

            fft_input,
            fft_output,
            fft_scratch,

            ring: [0.0; FFT_SIZE],
            ring_pos: 0,
            primed: 0,
            hop_accum: 0,

            dc_prev_x: 0.0,
            dc_prev_y: 0.0,
            gate_open: false,

            power: [0.0; SPECTRUM_LEN],
            mag: [0.0; SPECTRUM_LEN],
            prev_mag: [0.0; SPECTRUM_LEN],
            prev_log_mag: [0.0; SPECTRUM_LEN],

            bands: [
                BandTracker::default(),
                BandTracker::default(),
                BandTracker::default(),
            ],
            bass: BandTracker::default(),

            flux_history: [0.0; ONSET_MEDIAN_LEN],
            flux_pos: 0,
            flux_filled: 0,
            flux_peak: 0.25,
            onset_env: 0.0,

            odf_history: [0.0; ODF_HISTORY_LEN],
            odf_pos: 0,
            odf_filled: 0,
            prev_onset_raw: 0.0,
            silent_frames: 0,
            beat_confidence: 0.0,
            beat_period: 22.0,
            beat_phase: 0.0,
            beat_env: 0.0,

            chroma_env: [0.0; 12],
            harmony_env: 0.0,
            last_pitch_class: None,

            last_enhanced: false,
        }
    }

    /// Clear all streaming buffers and adaptive history while keeping allocated plans.
    pub(super) fn reset(&mut self) {
        self.ring.fill(0.0);
        self.ring_pos = 0;
        self.primed = 0;
        self.hop_accum = 0;

        self.dc_prev_x = 0.0;
        self.dc_prev_y = 0.0;
        self.gate_open = false;

        self.power.fill(0.0);
        self.mag.fill(0.0);
        self.prev_mag.fill(0.0);
        self.prev_log_mag.fill(0.0);

        for band in &mut self.bands {
            band.reset();
        }
        self.reset_enhanced_state();
        self.last_enhanced = false;
    }

    fn reset_enhanced_state(&mut self) {
        self.bass.reset();

        self.flux_history.fill(0.0);
        self.flux_pos = 0;
        self.flux_filled = 0;
        self.flux_peak = 0.25;
        self.onset_env = 0.0;

        self.odf_history.fill(0.0);
        self.odf_pos = 0;
        self.odf_filled = 0;
        self.prev_onset_raw = 0.0;
        self.silent_frames = 0;
        self.beat_confidence = 0.0;
        self.beat_period = 22.0;
        self.beat_phase = 0.0;
        self.beat_env = 0.0;

        self.chroma_env.fill(0.0);
        self.harmony_env = 0.0;
        self.last_pitch_class = None;
    }

    /// Push consecutive mono 22,050 Hz samples and return cues for the latest completed window.
    pub(super) fn push(&mut self, samples: &[f32], enhanced: bool) -> Option<Cues> {
        if samples.is_empty() {
            return None;
        }
        if !enhanced && self.last_enhanced {
            self.reset_enhanced_state();
        }
        self.last_enhanced = enhanced;

        let mut latest = None;
        for &raw in samples {
            let x = if raw.is_finite() {
                raw.clamp(-4.0, 4.0)
            } else {
                0.0
            };
            let y = x - self.dc_prev_x + 0.995 * self.dc_prev_y;
            self.dc_prev_x = x;
            self.dc_prev_y = if y.is_finite() { y } else { 0.0 };

            self.ring[self.ring_pos] = self.dc_prev_y;
            self.ring_pos = (self.ring_pos + 1) % FFT_SIZE;

            if self.primed < FFT_SIZE {
                self.primed += 1;
                if self.primed == FFT_SIZE {
                    self.hop_accum = 0;
                    latest = Some(self.process_frame(enhanced));
                }
            } else {
                self.hop_accum += 1;
                if self.hop_accum >= HOP_SIZE {
                    self.hop_accum = 0;
                    latest = Some(self.process_frame(enhanced));
                }
            }
        }

        latest
    }

    fn process_frame(&mut self, enhanced: bool) -> Cues {
        let split = FFT_SIZE - self.ring_pos;
        for i in 0..split {
            self.fft_input[i] = self.ring[self.ring_pos + i] * self.window[i];
        }
        for i in 0..self.ring_pos {
            self.fft_input[split + i] = self.ring[i] * self.window[split + i];
        }

        if self
            .fft
            .process_with_scratch(
                &mut self.fft_input,
                &mut self.fft_output,
                &mut self.fft_scratch,
            )
            .is_err()
        {
            return Cues::default();
        }

        for (k, c) in self.fft_output.iter().enumerate() {
            let scale = if k == 0 || k == SPECTRUM_LEN - 1 {
                self.power_scale_edge
            } else {
                self.power_scale_ac
            };
            let p = (c.re * c.re + c.im * c.im) * scale;
            self.power[k] = if p.is_finite() { p } else { 0.0 };
            self.mag[k] = self.power[k].sqrt();
        }

        let total_power: f32 = self.power[LOW_BIN_START..=HIGH_BIN_END].iter().sum();
        let total_rms = total_power.sqrt();
        if !self.gate_open && total_rms >= SILENCE_OPEN_RMS {
            self.gate_open = true;
        } else if self.gate_open && total_rms < SILENCE_CLOSE_RMS {
            self.gate_open = false;
        }

        let low = self.update_band(0, LOW_BIN_START, LOW_BIN_END);
        let mid = self.update_band(1, MID_BIN_START, MID_BIN_END);
        let high = self.update_band(2, HIGH_BIN_START, HIGH_BIN_END);

        let mut cues = Cues {
            bands: [low, mid, high],
            ..Cues::default()
        };

        if enhanced {
            cues.bass = self.update_bass();
            let onset_raw = self.update_onset();
            cues.onset = clamp_unit(self.onset_env);
            cues.beat = self.update_beat(onset_raw);
            cues.beat_meter = Some(cues.beat);
            let (harmony, pitch_class) = self.update_harmony_and_chroma();
            cues.harmony = harmony;
            cues.pitch_class = pitch_class;
        }

        self.prev_mag.copy_from_slice(&self.mag);
        cues
    }

    fn update_band(&mut self, idx: usize, bin_start: usize, bin_end: usize) -> f32 {
        let mut band_power = 0.0_f32;
        let mut band_flux = 0.0_f32;
        for k in bin_start..=bin_end {
            band_power += self.power[k];
            let diff = self.mag[k] - self.prev_mag[k];
            if diff > 0.0 {
                band_flux += diff;
            }
        }
        let band_rms = band_power.sqrt();
        self.bands[idx].update(band_rms, band_flux, self.gate_open)
    }

    fn update_bass(&mut self) -> f32 {
        let mut bass_power = 0.0_f32;
        let mut bass_flux = 0.0_f32;
        for k in BASS_BIN_START..=BASS_BIN_END {
            bass_power += self.power[k];
            let diff = self.mag[k] - self.prev_mag[k];
            if diff > 0.0 {
                bass_flux += diff;
            }
        }
        let bass_rms = bass_power.sqrt();
        self.bass.update(bass_rms, bass_flux, self.gate_open)
    }

    fn update_onset(&mut self) -> f32 {
        let mut weighted_flux = 0.0_f32;
        for k in FLUX_BIN_START..=FLUX_BIN_END {
            let log_mag = (1.0 + 60.0 * self.mag[k]).ln();
            let diff = (log_mag - self.prev_log_mag[k]).max(0.0);
            let weight = if k <= 186 { 1.3 } else { 0.8 };
            weighted_flux += weight * diff;
            self.prev_log_mag[k] = log_mag;
        }
        let flux = weighted_flux / 30.0;

        self.flux_history[self.flux_pos] = flux;
        self.flux_pos = (self.flux_pos + 1) % ONSET_MEDIAN_LEN;
        if self.flux_filled < ONSET_MEDIAN_LEN {
            self.flux_filled += 1;
        }

        let median = median_prefix(&self.flux_history, self.flux_filled);
        let excess = if self.gate_open {
            (flux - (1.45 * median + 0.05)).max(0.0)
        } else {
            0.0
        };

        let alpha_peak_down = exp_coeff(FRAME_DT, 2.5);
        if excess > self.flux_peak {
            self.flux_peak = excess;
        } else {
            self.flux_peak += alpha_peak_down * (0.25 - self.flux_peak);
        }

        let onset_raw = if self.gate_open {
            (excess / self.flux_peak.max(0.25)).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let decay = (-FRAME_DT / 0.10).exp();
        self.onset_env = (self.onset_env * decay).max(onset_raw);
        if !self.gate_open && self.onset_env < 1.0e-4 {
            self.onset_env = 0.0;
        }
        onset_raw
    }

    fn update_beat(&mut self, onset_raw: f32) -> f32 {
        if self.gate_open {
            self.silent_frames = 0;
        } else {
            self.silent_frames = self.silent_frames.saturating_add(1);
        }

        // Lightly broaden single-frame onset impulses so fractional BPM periods correlate cleanly.
        let odf_entry = (onset_raw + 0.5 * self.prev_onset_raw).clamp(0.0, 1.0);
        self.prev_onset_raw = onset_raw;

        self.odf_history[self.odf_pos] = odf_entry;
        self.odf_pos = (self.odf_pos + 1) % ODF_HISTORY_LEN;
        if self.odf_filled < ODF_HISTORY_LEN {
            self.odf_filled += 1;
        }

        let recently_active = self.silent_frames < 86; // ~2.0 s pause threshold
        let mut conf_raw = 0.0_f32;
        let mut best_lag = 22_usize;
        let mut candidate_period: Option<f32> = None;

        if recently_active && self.odf_filled >= 64 {
            let n = self.odf_filled;
            let peak_count = self.count_odf_peaks(n);

            if peak_count >= 3 {
                let mut r_vals = [0.0_f32; TEMPO_LAG_MAX + 1];
                for (lag, r_slot) in r_vals
                    .iter_mut()
                    .enumerate()
                    .take(TEMPO_LAG_MAX + 1)
                    .skip(TEMPO_LAG_MIN)
                {
                    *r_slot = self.odf_autocorr(n, lag);
                }

                let mut best_score = 0.0_f32;
                let mut sum_r = 0.0_f32;
                for lag in TEMPO_LAG_MIN..=TEMPO_LAG_MAX {
                    let r1 = r_vals[lag];
                    sum_r += r1;
                    let r2 = if lag * 2 <= TEMPO_LAG_MAX {
                        r_vals[lag * 2]
                    } else {
                        0.0
                    };
                    let score = (r1 + 0.35 * r2) / 1.35;
                    if score > best_score {
                        best_score = score;
                        best_lag = lag;
                    }
                }

                let mean_r = sum_r / (TEMPO_LAG_MAX - TEMPO_LAG_MIN + 1) as f32;
                let best_r = r_vals[best_lag];
                let contrast = (best_r - mean_r).max(0.0);

                let r_conf = ((best_r - 0.25) / 0.45).clamp(0.0, 1.0);
                let c_conf = ((contrast - 0.12) / 0.25).clamp(0.0, 1.0);
                conf_raw = r_conf * c_conf;

                let period = if best_lag > TEMPO_LAG_MIN && best_lag < TEMPO_LAG_MAX {
                    let y0 = r_vals[best_lag - 1];
                    let y1 = r_vals[best_lag];
                    let y2 = r_vals[best_lag + 1];
                    let denom = y0 - 2.0 * y1 + y2;
                    if denom < -1.0e-6 {
                        let delta = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
                        (best_lag as f32 + delta).clamp(TEMPO_LAG_MIN as f32, TEMPO_LAG_MAX as f32)
                    } else {
                        best_lag as f32
                    }
                } else {
                    best_lag as f32
                };
                if conf_raw > 0.0 {
                    candidate_period = Some(period);
                }
            }
        }

        if let Some(period) = candidate_period {
            if self.beat_confidence < 0.20 {
                self.beat_period = period;
            } else {
                let delta = (period - self.beat_period).clamp(-0.75, 0.75);
                self.beat_period =
                    (self.beat_period + delta).clamp(TEMPO_LAG_MIN as f32, TEMPO_LAG_MAX as f32);
            }
        }

        let alpha_conf = if conf_raw > self.beat_confidence {
            exp_coeff(FRAME_DT, 0.20)
        } else if recently_active {
            exp_coeff(FRAME_DT, 0.80)
        } else {
            exp_coeff(FRAME_DT, 0.25)
        };
        self.beat_confidence += alpha_conf * (conf_raw - self.beat_confidence);
        if conf_raw == 0.0 && self.beat_confidence < 1.0e-3 {
            self.beat_confidence = 0.0;
        }

        let decay = (-FRAME_DT / 0.14).exp();
        self.beat_env *= decay;

        if recently_active && self.beat_confidence >= 0.20 {
            let mut unwrapped_phase = self.beat_phase + 1.0 / self.beat_period;

            if onset_raw > 0.25 {
                let wrapped = unwrapped_phase.rem_euclid(1.0);
                let err = if wrapped > 0.5 {
                    1.0 - wrapped
                } else {
                    -wrapped
                };
                unwrapped_phase += 0.35 * onset_raw * err;
            }

            let crossed_beat = unwrapped_phase >= 1.0;
            let wrapped_now = unwrapped_phase.rem_euclid(1.0);
            self.beat_phase = wrapped_now;

            let near_beat = !(0.15..=0.85).contains(&wrapped_now);
            if crossed_beat || (onset_raw > 0.45 && near_beat) {
                self.beat_env = self.beat_env.max(self.beat_confidence);
            }
        } else {
            self.beat_phase = 0.0;
            if self.beat_env < 1.0e-4 {
                self.beat_env = 0.0;
            }
        }

        if self.beat_confidence >= 0.20 {
            clamp_unit(self.beat_env)
        } else {
            0.0
        }
    }

    fn odf_at(&self, back: usize) -> f32 {
        let idx = (self.odf_pos + ODF_HISTORY_LEN - 1 - back) % ODF_HISTORY_LEN;
        self.odf_history[idx]
    }

    fn count_odf_peaks(&self, len: usize) -> usize {
        let mut count = 0_usize;
        let mut last_peak_back: Option<usize> = None;
        for back in 1..len.saturating_sub(1) {
            let v = self.odf_at(back);
            if v >= 0.20
                && v >= self.odf_at(back - 1)
                && v >= self.odf_at(back + 1)
                && last_peak_back.is_none_or(|prev| back - prev >= 8)
            {
                count += 1;
                last_peak_back = Some(back);
            }
        }
        count
    }

    fn odf_autocorr(&self, len: usize, lag: usize) -> f32 {
        let overlap = len.saturating_sub(lag);
        if overlap < lag.max(24) {
            return 0.0;
        }
        let mut num = 0.0_f32;
        let mut norm_a = 0.0_f32;
        let mut norm_b = 0.0_f32;
        for i in 0..overlap {
            let a = self.odf_at(i);
            let b = self.odf_at(i + lag);
            num += a * b;
            norm_a += a * a;
            norm_b += b * b;
        }
        let denom = (norm_a * norm_b).sqrt();
        if denom > 1.0e-6 {
            (num / denom).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    fn update_harmony_and_chroma(&mut self) -> (f32, Option<u8>) {
        let mut chroma_inst = [0.0_f32; 12];
        let bin_hz = ANALYSIS_RATE as f32 / FFT_SIZE as f32;

        let mut arith_sum = 0.0_f32;
        let mut log_sum = 0.0_f32;
        let count = (CHROMA_BIN_END - CHROMA_BIN_START + 1) as f32;

        for k in CHROMA_BIN_START..=CHROMA_BIN_END {
            let p = self.power[k];
            arith_sum += p;
            log_sum += (p + 1.0e-12).ln();

            let m = self.mag[k];
            if m > 5.0e-4 && m > self.mag[k - 1] && m >= self.mag[k + 1] {
                let m0 = self.mag[k - 1];
                let m2 = self.mag[k + 1];
                let denom = m0 - 2.0 * m + m2;
                let delta = if denom < -1.0e-9 {
                    (0.5 * (m0 - m2) / denom).clamp(-0.5, 0.5)
                } else {
                    0.0
                };
                let freq = (k as f32 + delta) * bin_hz;
                if freq >= 55.0 {
                    let midi = 69.0 + 12.0 * (freq / 440.0).log2();
                    let pc = (midi.round() as i32).rem_euclid(12) as usize;
                    chroma_inst[pc] += p;
                }
            }
        }

        let tonality = if self.gate_open && arith_sum > 1.0e-8 {
            let arith_mean = arith_sum / count;
            let geom_mean = (log_sum / count).exp();
            let flatness = (geom_mean / arith_mean).clamp(0.0, 1.0);
            ((0.52 - flatness) / 0.45).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let alpha_c_up = exp_coeff(FRAME_DT, 0.05);
        let alpha_c_down = exp_coeff(FRAME_DT, 0.20);
        for (env_slot, &inst) in self.chroma_env.iter_mut().zip(chroma_inst.iter()) {
            let target = if self.gate_open { inst } else { 0.0 };
            let alpha = if target > *env_slot {
                alpha_c_up
            } else {
                alpha_c_down
            };
            *env_slot += alpha * (target - *env_slot);
            if target == 0.0 && *env_slot < 1.0e-9 {
                *env_slot = 0.0;
            }
        }

        let chroma_sum: f32 = self.chroma_env.iter().sum();
        let mut sorted = self.chroma_env;
        sorted.sort_by(|a, b| b.total_cmp(a));
        let top3_sum = sorted[0] + sorted[1] + sorted[2];

        let concentration = if chroma_sum > 1.0e-8 {
            ((top3_sum / chroma_sum - 0.30) / 0.60).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let harmony_target = if self.gate_open {
            (tonality * concentration).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let alpha_h = if harmony_target > self.harmony_env {
            exp_coeff(FRAME_DT, 0.08)
        } else {
            exp_coeff(FRAME_DT, 0.22)
        };
        self.harmony_env += alpha_h * (harmony_target - self.harmony_env);
        if harmony_target == 0.0 && self.harmony_env < 1.0e-4 {
            self.harmony_env = 0.0;
        }
        let harmony = clamp_unit(self.harmony_env);

        let pitch_class = if self.gate_open && harmony > 0.20 && chroma_sum > 1.0e-8 {
            let (mut best_pc, mut best_val) = (0_usize, self.chroma_env[0]);
            for (pc, &val) in self.chroma_env.iter().enumerate().skip(1) {
                if val > best_val {
                    best_val = val;
                    best_pc = pc;
                }
            }
            if let Some(prev) = self.last_pitch_class {
                let prev_val = self.chroma_env[prev as usize];
                if prev_val >= 0.90 * best_val {
                    best_pc = prev as usize;
                    best_val = prev_val;
                }
            }
            if best_val > 0.18 * chroma_sum {
                self.last_pitch_class = Some(best_pc as u8);
                Some(best_pc as u8)
            } else {
                self.last_pitch_class = None;
                None
            }
        } else {
            self.last_pitch_class = None;
            None
        };

        (harmony, pitch_class)
    }
}

#[inline]
fn exp_coeff(dt: f32, tau: f32) -> f32 {
    1.0 - (-dt / tau).exp()
}

fn median_prefix(buf: &[f32; ONSET_MEDIAN_LEN], len: usize) -> f32 {
    if len == 0 {
        return 0.0;
    }
    let mut tmp = *buf;
    let slice = &mut tmp[..len];
    slice.sort_by(|a, b| a.total_cmp(b));
    slice[len / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gen_sine(freq_hz: f32, amp: f32, len: usize) -> Vec<f32> {
        let two_pi_f = 2.0 * PI * freq_hz / ANALYSIS_RATE as f32;
        (0..len)
            .map(|i| amp * (two_pi_f * i as f32).sin())
            .collect()
    }

    fn gen_white_noise(amp: f32, len: usize, mut seed: u32) -> Vec<f32> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let unit = (seed as f32 / u32::MAX as f32) * 2.0 - 1.0;
            out.push(amp * unit);
        }
        out
    }

    fn push_in_chunks(
        analyzer: &mut Analyzer,
        samples: &[f32],
        chunk_size: usize,
        enhanced: bool,
    ) -> Vec<Cues> {
        let mut out = Vec::new();
        for chunk in samples.chunks(chunk_size) {
            if let Some(cues) = analyzer.push(chunk, enhanced) {
                out.push(cues);
            }
        }
        out
    }

    fn assert_cues_bounded(c: Cues) {
        for b in c.bands {
            assert!(b.is_finite() && (0.0..=1.0).contains(&b));
        }
        assert!(c.onset.is_finite() && (0.0..=1.0).contains(&c.onset));
        assert!(c.beat.is_finite() && (0.0..=1.0).contains(&c.beat));
        assert!(c.bass.is_finite() && (0.0..=1.0).contains(&c.bass));
        assert!(c.harmony.is_finite() && (0.0..=1.0).contains(&c.harmony));
        if let Some(pc) = c.pitch_class {
            assert!(pc < 12);
        }
    }

    #[test]
    fn quiet_and_silence_stay_gated() {
        let mut analyzer = Analyzer::new();
        let silence = vec![0.0_f32; ANALYSIS_RATE as usize];
        let cues = push_in_chunks(&mut analyzer, &silence, 512, true);
        assert!(!cues.is_empty());
        for c in cues {
            assert_eq!(
                c,
                Cues {
                    beat_meter: Some(0.0),
                    ..Cues::default()
                }
            );
        }

        let quiet_noise = gen_white_noise(1.5e-4, ANALYSIS_RATE as usize, 0x1234_5678);
        let cues = push_in_chunks(&mut analyzer, &quiet_noise, 512, true);
        assert!(!cues.is_empty());
        for c in cues {
            assert_cues_bounded(c);
            assert_eq!(c.bands, [0.0, 0.0, 0.0]);
            assert_eq!(c.onset, 0.0);
            assert_eq!(c.beat, 0.0);
            assert_eq!(c.bass, 0.0);
            assert_eq!(c.harmony, 0.0);
            assert_eq!(c.pitch_class, None);
        }
    }

    #[test]
    fn sine_waves_isolate_bands_bass_and_pitch() {
        let len = ANALYSIS_RATE as usize; // 1.0s

        // Low sine (80 Hz): low band + bass + harmony
        let mut analyzer = Analyzer::new();
        let low_sine = gen_sine(80.0, 0.5, len);
        let cues = push_in_chunks(&mut analyzer, &low_sine, 512, true);
        let last = *cues.last().unwrap();
        assert_cues_bounded(last);
        assert!(last.bands[0] > 0.6, "low band={}", last.bands[0]);
        assert_eq!(last.bands[1], 0.0);
        assert_eq!(last.bands[2], 0.0);
        assert!(last.bass > 0.6, "bass={}", last.bass);

        // Mid sine (440 Hz = A4 = pitch_class 9)
        analyzer.reset();
        let mid_sine = gen_sine(440.0, 0.5, len);
        let cues = push_in_chunks(&mut analyzer, &mid_sine, 512, true);
        let last = *cues.last().unwrap();
        assert_cues_bounded(last);
        assert_eq!(last.bands[0], 0.0);
        assert!(last.bands[1] > 0.6, "mid band={}", last.bands[1]);
        assert_eq!(last.bands[2], 0.0);
        assert_eq!(last.bass, 0.0);
        assert!(last.harmony > 0.6, "harmony={}", last.harmony);
        assert_eq!(last.pitch_class, Some(9));

        // High sine (5000 Hz)
        analyzer.reset();
        let high_sine = gen_sine(5000.0, 0.5, len);
        let cues = push_in_chunks(&mut analyzer, &high_sine, 512, true);
        let last = *cues.last().unwrap();
        assert_cues_bounded(last);
        assert_eq!(last.bands[0], 0.0);
        assert_eq!(last.bands[1], 0.0);
        assert!(last.bands[2] > 0.6, "high band={}", last.bands[2]);
        assert_eq!(last.bass, 0.0);
    }

    #[test]
    fn basic_mode_leaves_enhanced_fields_zeroed() {
        let mut analyzer = Analyzer::new();
        let low = gen_sine(90.0, 0.4, ANALYSIS_RATE as usize);
        let mid = gen_sine(440.0, 0.4, ANALYSIS_RATE as usize);
        let mixed: Vec<f32> = low.iter().zip(mid.iter()).map(|(a, b)| a + b).collect();
        let cues = push_in_chunks(&mut analyzer, &mixed, 512, false);
        let last = *cues.last().unwrap();
        assert!(last.bands[0] > 0.5);
        assert!(last.bands[1] > 0.5);
        assert_eq!(last.onset, 0.0);
        assert_eq!(last.beat, 0.0);
        assert_eq!(last.bass, 0.0);
        assert_eq!(last.harmony, 0.0);
        assert_eq!(last.pitch_class, None);
    }

    #[test]
    fn attack_and_decay_envelopes() {
        let mut analyzer = Analyzer::new();
        let pre_silence = vec![0.0_f32; ANALYSIS_RATE as usize / 2];
        let tone = gen_sine(500.0, 0.6, ANALYSIS_RATE as usize / 2);
        let post_silence = vec![0.0_f32; ANALYSIS_RATE as usize];

        let _ = push_in_chunks(&mut analyzer, &pre_silence, 512, true);
        let active_cues = push_in_chunks(&mut analyzer, &tone, 512, true);
        let peak_mid = active_cues
            .iter()
            .map(|c| c.bands[1])
            .fold(0.0_f32, f32::max);
        let peak_onset = active_cues.iter().map(|c| c.onset).fold(0.0_f32, f32::max);
        assert!(peak_mid > 0.6, "peak_mid={peak_mid}");
        assert!(peak_onset > 0.4, "peak_onset={peak_onset}");

        let decay_cues = push_in_chunks(&mut analyzer, &post_silence, 512, true);
        let end = *decay_cues.last().unwrap();
        assert!(end.bands[1] < 0.05, "end mid={}", end.bands[1]);
        assert!(end.onset < 0.02, "end onset={}", end.onset);
        assert!(decay_cues[2].bands[1] > decay_cues[10].bands[1]);
    }

    #[test]
    fn isolated_burst_vs_rhythmic_pattern() {
        let sr = ANALYSIS_RATE as usize;
        let hit_len = sr / 25; // 40 ms burst
        let noise_hit = gen_white_noise(0.35, hit_len, 0xCAFE_BABE);
        let thump_hit = gen_sine(75.0, 0.6, hit_len);
        let burst: Vec<f32> = noise_hit
            .iter()
            .zip(thump_hit.iter())
            .enumerate()
            .map(|(i, (n, t))| {
                let env = (1.0 - i as f32 / hit_len as f32).powf(1.5);
                (n + t) * env
            })
            .collect();

        // Isolated burst: 1s silence + 1 burst + 2.5s silence
        let mut isolated_audio = vec![0.0_f32; sr];
        isolated_audio.extend_from_slice(&burst);
        isolated_audio.extend(std::iter::repeat_n(0.0_f32, sr * 5 / 2));

        let mut analyzer = Analyzer::new();
        let iso_cues = push_in_chunks(&mut analyzer, &isolated_audio, 512, true);
        let iso_max_onset = iso_cues.iter().map(|c| c.onset).fold(0.0_f32, f32::max);
        let iso_max_beat = iso_cues.iter().map(|c| c.beat).fold(0.0_f32, f32::max);
        assert!(iso_max_onset > 0.5, "iso_max_onset={iso_max_onset}");
        assert!(iso_max_beat < 0.15, "iso_max_beat={iso_max_beat}");

        // Rhythmic pattern: 120 BPM (every 0.5s) for 4.5s
        let beat_interval = sr / 2;
        let mut rhythmic_audio = vec![0.0_f32; sr * 9 / 2];
        for beat_idx in 0..9 {
            let start = beat_idx * beat_interval;
            for (j, &s) in burst.iter().enumerate() {
                if start + j < rhythmic_audio.len() {
                    rhythmic_audio[start + j] += s;
                }
            }
        }

        analyzer.reset();
        let rhy_cues = push_in_chunks(&mut analyzer, &rhythmic_audio, 512, true);
        let half = rhy_cues.len() / 2;
        let rhy_late_beat = rhy_cues[half..]
            .iter()
            .map(|c| c.beat)
            .fold(0.0_f32, f32::max);
        assert!(
            rhy_late_beat > 0.45 && rhy_late_beat > iso_max_beat + 0.3,
            "rhy_late_beat={rhy_late_beat}, iso_max_beat={iso_max_beat}"
        );

        // Irregular non-periodic bursts should have much weaker beat confidence than steady rhythm.
        let irregular_offsets = [
            0,
            sr / 5,
            sr * 7 / 10,
            sr,
            sr * 17 / 10,
            sr * 26 / 10,
            sr * 31 / 10,
        ];
        let mut irregular_audio = vec![0.0_f32; sr * 9 / 2];
        for &start in &irregular_offsets {
            for (j, &s) in burst.iter().enumerate() {
                if start + j < irregular_audio.len() {
                    irregular_audio[start + j] += s;
                }
            }
        }
        analyzer.reset();
        let irr_cues = push_in_chunks(&mut analyzer, &irregular_audio, 512, true);
        let irr_max_beat = irr_cues.iter().map(|c| c.beat).fold(0.0_f32, f32::max);
        assert!(
            rhy_late_beat > irr_max_beat + 0.25,
            "rhy_late_beat={rhy_late_beat}, irr_max_beat={irr_max_beat}"
        );
    }

    #[test]
    fn large_chunk_preserves_recent_attack() {
        let mut analyzer = Analyzer::new();
        let silence = vec![0.0_f32; FFT_SIZE];
        assert!(analyzer.push(&silence, true).is_some());

        // Single chunk spanning 4 hops (~93 ms) with an attack in the first hop.
        let mut chunk = gen_sine(100.0, 0.7, HOP_SIZE);
        chunk.resize(4 * HOP_SIZE, 0.0);
        let cues = analyzer.push(&chunk, true).unwrap();
        assert!(cues.onset > 0.3, "onset={}", cues.onset);
        assert!(cues.bands[0] > 0.3, "low={}", cues.bands[0]);
    }

    #[test]
    fn chunk_size_invariance_and_reset() {
        let total = FFT_SIZE + 24 * HOP_SIZE; // aligns exactly on a hop
        let low = gen_sine(85.0, 0.35, total);
        let high = gen_sine(4200.0, 0.25, total);
        let signal: Vec<f32> = low.iter().zip(high.iter()).map(|(a, b)| a + b).collect();

        let mut a1 = Analyzer::new();
        let c1 = *push_in_chunks(&mut a1, &signal, 256, true).last().unwrap();

        let mut a2 = Analyzer::new();
        let c2 = *push_in_chunks(&mut a2, &signal, 1024, true).last().unwrap();

        let mut a3 = Analyzer::new();
        let c3 = a3.push(&signal, true).unwrap();

        assert_eq!(c1, c2);
        assert_eq!(c1, c3);

        // Reset restores identical behavior and clears prior state.
        a1.reset();
        let c1_replayed = *push_in_chunks(&mut a1, &signal, 512, true).last().unwrap();
        assert_eq!(c1, c1_replayed);

        a1.reset();
        let silence = vec![0.0_f32; FFT_SIZE + 4 * HOP_SIZE];
        let c_silent = a1.push(&silence, true).unwrap();
        assert_eq!(
            c_silent,
            Cues {
                beat_meter: Some(0.0),
                ..Cues::default()
            }
        );
    }

    #[test]
    fn sustained_harmony_vs_unpitched_noise() {
        let len = ANALYSIS_RATE as usize;
        // C major triad: C4 (261.63), E4 (329.63), G4 (392.00)
        let c4 = gen_sine(261.63, 0.25, len);
        let e4 = gen_sine(329.63, 0.22, len);
        let g4 = gen_sine(392.00, 0.22, len);
        let chord: Vec<f32> = (0..len).map(|i| c4[i] + e4[i] + g4[i]).collect();

        let mut analyzer = Analyzer::new();
        let chord_cues = push_in_chunks(&mut analyzer, &chord, 512, true);
        let chord_last = *chord_cues.last().unwrap();
        assert!(
            chord_last.harmony > 0.55,
            "chord harmony={}",
            chord_last.harmony
        );
        assert!(
            matches!(chord_last.pitch_class, Some(0 | 4 | 7)),
            "pitch_class={:?}",
            chord_last.pitch_class
        );

        analyzer.reset();
        let noise = gen_white_noise(0.35, len, 0xDEAD_BEEF);
        let noise_cues = push_in_chunks(&mut analyzer, &noise, 512, true);
        let noise_last = *noise_cues.last().unwrap();
        assert!(
            noise_last.harmony < 0.25,
            "noise harmony={}",
            noise_last.harmony
        );
    }

    #[test]
    fn empty_and_non_finite_inputs_stay_bounded() {
        let mut analyzer = Analyzer::new();
        assert_eq!(analyzer.push(&[], true), None);

        let mut dirty = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 50.0, -50.0];
        dirty.resize(FFT_SIZE + 2 * HOP_SIZE, 0.25);
        let cues = analyzer.push(&dirty, true).unwrap();
        assert_cues_bounded(cues);
    }

    #[test]
    fn beat_phase_backward_correction_does_not_false_trigger_crossing() {
        let mut analyzer = Analyzer::new();
        analyzer.gate_open = true;
        analyzer.silent_frames = 0;
        analyzer.beat_confidence = 0.9;
        analyzer.beat_period = 22.0;
        analyzer.beat_phase = 0.45;
        analyzer.beat_env = 0.0;

        // Strong onset just before half-beat pulls phase backward (< 0.45) without crossing 1.0.
        let beat = analyzer.update_beat(0.9);
        assert!(
            analyzer.beat_phase < 0.45,
            "expected backward phase correction, got {}",
            analyzer.beat_phase
        );
        assert_eq!(beat, 0.0);

        // Genuine forward crossing across 1.0 triggers beat pulse.
        analyzer.beat_confidence = 0.9;
        analyzer.beat_phase = 0.97;
        analyzer.beat_env = 0.0;
        let beat_cross = analyzer.update_beat(0.0);
        assert!(beat_cross > 0.7, "beat_cross={beat_cross}");
        assert!(analyzer.beat_phase < 0.1, "phase={}", analyzer.beat_phase);

        // Near-beat strong onset just before 1.0 still triggers beat pulse.
        analyzer.beat_confidence = 0.9;
        analyzer.beat_phase = 0.89;
        analyzer.beat_env = 0.0;
        let beat_near = analyzer.update_beat(0.8);
        assert!(beat_near > 0.7, "beat_near={beat_near}");
    }
}
