use super::{Cues, DrumTick};
use std::time::{Duration, Instant};

const SPACING: Duration = Duration::from_millis(400);
const PULSE: Duration = Duration::from_millis(100);
const TRIGGER: f32 = 0.52;
const REARM: f32 = 0.34;
const BASS_BEAT_LIFT: f32 = 0.25;

fn bass_with_beat(bass: f32, beat: Option<f32>) -> f32 {
    let beat = beat.unwrap_or_default().clamp(0.0, 1.0);
    // Let the mix beat accent the bass envelope without inventing bass when
    // its stem is quiet or turning the larger surfaces into another flash.
    (bass + BASS_BEAT_LIFT * beat * (2.0 * bass).clamp(0.0, 1.0) * (1.0 - bass)).clamp(0.0, 1.0)
}

/// Limits bright percussion on the player, not audio or diagnostic meters.
#[derive(Default)]
pub(crate) struct FlashLimiter {
    source: Option<u64>,
    uses_stems: bool,
    prior_high: bool,
    last_tick: Option<DrumTick>,
    last_onset: Option<Instant>,
    visible_until: Option<Instant>,
    strength: f32,
}

impl FlashLimiter {
    pub(crate) fn filter(
        &mut self,
        now: Instant,
        source: u64,
        playing: bool,
        mut cues: Cues,
    ) -> Cues {
        let uses_stems = cues.stems.is_some();
        if !playing || self.source != Some(source) || self.uses_stems != uses_stems {
            self.visible_until = None;
            self.prior_high = false;
            self.last_tick = None;
        }
        self.source = Some(source);
        self.uses_stems = uses_stems;
        if !playing || !uses_stems {
            cues.drum_tick = None;
            cues.drum_snap = None;
        }
        let input = cues.stems.map_or_else(
            || cues.onset.max(cues.beat * 0.88).max(cues.bands[2] * 0.82),
            |stems| cues.drum_snap.unwrap_or(stems[0]),
        );
        if playing {
            if input <= REARM {
                self.prior_high = false;
                self.visible_until = None;
            } else {
                if cues.drum_tick.is_some() && cues.drum_tick != self.last_tick {
                    self.prior_high = false;
                }
                if input >= TRIGGER && !self.prior_high {
                    self.prior_high = true;
                    if self
                        .last_onset
                        .is_none_or(|last| now.saturating_duration_since(last) >= SPACING)
                    {
                        self.last_onset = Some(now);
                        self.visible_until = Some(now + PULSE);
                        self.strength = input.clamp(0.0, 1.0);
                    }
                }
            }
        }
        self.last_tick = cues.drum_tick;
        let visible = if self.visible_until.is_some_and(|until| now < until) {
            self.strength
        } else {
            0.0
        };
        if let Some(stems) = &mut cues.stems {
            stems[0] = visible;
            if playing {
                stems[1] = bass_with_beat(stems[1], cues.beat_meter);
            }
        } else {
            cues.onset = visible;
            cues.beat = 0.0;
            cues.bands[2] = 0.0;
        }
        cues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muted_ticks_pass_during_bright_flash_cooldown() {
        use crate::reactive::DrumTick;
        let start = Instant::now();
        let mut limiter = FlashLimiter::default();
        let drums = |strength, drum_tick| Cues {
            stems: Some([strength, 0.0, 0.0, 0.0]),
            drum_tick,
            ..Cues::default()
        };
        assert_eq!(
            limiter
                .filter(start, 1, true, drums(0.9, Some(DrumTick::Up)))
                .stems
                .unwrap()[0],
            0.9
        );
        limiter.filter(start + PULSE, 1, true, drums(0.0, None));
        let next = limiter.filter(start + PULSE * 2, 1, true, drums(0.9, Some(DrumTick::Down)));
        assert_eq!(next.stems.unwrap()[0], 0.0);
        assert_eq!(next.drum_tick, Some(DrumTick::Down));
        assert_eq!(
            limiter
                .filter(
                    start + PULSE * 2,
                    1,
                    false,
                    drums(0.9, Some(DrumTick::Down))
                )
                .drum_tick,
            None
        );
    }

    #[test]
    fn drum_snap_rearms_bright_flashes_even_when_drum_bed_stays_elevated() {
        let start = Instant::now();
        let mut limiter = FlashLimiter::default();
        let groove = |snap, drum_tick| Cues {
            // Sustained drum RMS stays above REARM (0.34), as in breakbeats.
            stems: Some([0.75, 0.4, 0.2, 0.3]),
            drum_tick,
            drum_snap: Some(snap),
            ..Cues::default()
        };
        let t = |ms| start + Duration::from_millis(ms);
        assert_eq!(
            limiter
                .filter(t(0), 1, true, groove(0.82, Some(DrumTick::Up)))
                .stems
                .unwrap()[0],
            0.82
        );
        assert_eq!(
            limiter
                .filter(t(100), 1, true, groove(0.0, None))
                .stems
                .unwrap()[0],
            0.0
        );
        assert_eq!(
            limiter
                .filter(t(200), 1, true, groove(0.75, Some(DrumTick::Down)))
                .stems
                .unwrap()[0],
            0.0
        );
        assert_eq!(
            limiter
                .filter(t(400), 1, true, groove(0.78, Some(DrumTick::Up)))
                .stems
                .unwrap()[0],
            0.78
        );
    }

    #[test]
    fn rapid_peaks_and_source_changes_share_one_cooldown() {
        let start = Instant::now();
        let mut limit = FlashLimiter::default();
        let mix = |onset| Cues {
            onset,
            beat_meter: Some(onset),
            ..Cues::default()
        };
        let t = |ms| start + Duration::from_millis(ms);
        assert_eq!(limit.filter(t(0), 1, true, mix(0.9)).onset, 0.9);
        assert_eq!(limit.filter(t(70), 1, true, mix(0.71)).onset, 0.9);
        assert_eq!(limit.filter(t(100), 1, true, mix(0.2)).onset, 0.0);
        assert_eq!(limit.filter(t(150), 2, true, mix(0.95)).onset, 0.0);
        assert_eq!(limit.filter(t(500), 2, true, mix(0.95)).onset, 0.0);
        assert_eq!(limit.filter(t(550), 2, true, mix(0.0)).onset, 0.0);
        assert_eq!(limit.filter(t(600), 2, true, mix(0.77)).onset, 0.77);
        assert_eq!(limit.filter(t(640), 2, false, mix(0.77)).onset, 0.0);
        assert_eq!(
            limit.filter(t(700), 2, true, mix(0.77)).beat_meter,
            Some(0.77)
        );
    }

    #[test]
    fn moderate_hits_can_retrigger_at_the_new_spacing_but_not_earlier() {
        let start = Instant::now();
        let mut limit = FlashLimiter::default();
        let onset_at = |limit: &mut FlashLimiter, ms, onset| {
            limit
                .filter(
                    start + Duration::from_millis(ms),
                    1,
                    true,
                    Cues {
                        onset,
                        ..Cues::default()
                    },
                )
                .onset
        };
        assert_eq!(onset_at(&mut limit, 0, 0.53), 0.53);
        assert_eq!(onset_at(&mut limit, 100, 0.0), 0.0);
        assert_eq!(onset_at(&mut limit, 390, 0.53), 0.0);
        assert_eq!(onset_at(&mut limit, 395, 0.0), 0.0);
        assert_eq!(onset_at(&mut limit, 400, 0.53), 0.53);
        assert_eq!(onset_at(&mut limit, 500, 0.53), 0.0);
    }

    #[test]
    fn filtering_visual_drums_preserves_other_stems_and_raw_meters() {
        let start = Instant::now();
        let mut limit = FlashLimiter::default();
        let cues = Cues {
            stems: Some([0.9, 0.2, 0.7, 0.5]),
            stem_rms: Some([0.5; 4]),
            beat_meter: Some(0.0),
            ..Cues::default()
        };
        assert_eq!(limit.filter(start, 1, true, cues), cues);
        let filtered = limit.filter(start + PULSE, 1, true, cues);
        assert_eq!(filtered.stems, Some([0.0, 0.2, 0.7, 0.5]));
        assert_eq!(filtered.stem_rms, cues.stem_rms);
        assert_eq!(filtered.beat_meter, cues.beat_meter);
    }

    #[test]
    fn mix_beat_accents_bass_without_false_bass_or_extra_flashes() {
        let now = Instant::now();
        let mut limit = FlashLimiter::default();
        let cues = Cues {
            stems: Some([0.0, 0.5, 0.7, 0.3]),
            stem_rms: Some([0.0, 0.1, 0.2, 0.3]),
            beat_meter: Some(1.0),
            ..Cues::default()
        };
        let visual = limit.filter(now, 1, true, cues);
        assert_eq!(visual.stems, Some([0.0, 0.625, 0.7, 0.3]));
        assert_eq!(visual.stem_rms, cues.stem_rms);
        assert_eq!(visual.beat_meter, cues.beat_meter);
        assert_eq!(bass_with_beat(0.0, Some(1.0)), 0.0);
        assert_eq!(bass_with_beat(1.0, Some(1.0)), 1.0);
        assert_eq!(bass_with_beat(0.5, None), 0.5);
    }
}
