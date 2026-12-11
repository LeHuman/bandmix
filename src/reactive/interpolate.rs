use super::Cues;
use std::time::{Duration, Instant};

const MAX_BLEND: Duration = Duration::from_millis(50);
const MAX_MARKER_AGE: Duration = Duration::from_millis(120);
const MAX_GAP: Duration = Duration::from_millis(150);

#[derive(Default)]
pub(crate) struct CueInterpolation(Option<Transition>);

struct Transition {
    at: Instant,
    source: u64,
    span: Duration,
    from: Cues,
    to: Cues,
}

impl CueInterpolation {
    pub(crate) fn push(&mut self, now: Instant, source: u64, playing: bool, cues: Cues) {
        if !playing {
            self.clear();
            return;
        }
        let prior = self.0.as_ref().filter(|last| {
            now >= last.at
                && now.duration_since(last.at) < MAX_GAP
                && source == last.source
                && cues.stems.is_some() == last.to.stems.is_some()
                && cues.stem_fallback == last.to.stem_fallback
        });
        let span = prior.map_or(Duration::ZERO, |last| {
            now.duration_since(last.at).min(MAX_BLEND)
        });
        let from = prior.map_or(cues, |last| last.sample(now));
        self.0 = Some(Transition {
            at: now,
            source,
            span,
            from,
            to: cues,
        });
    }

    pub(crate) fn sample(&self, now: Instant) -> Cues {
        self.0
            .as_ref()
            .map_or_else(Cues::default, |transition| transition.sample(now))
    }

    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }
}

impl Transition {
    fn sample(&self, now: Instant) -> Cues {
        let age = now.saturating_duration_since(self.at);
        if age >= MAX_GAP {
            return Cues::default();
        }
        let mut cues = self.to;
        if age >= MAX_MARKER_AGE {
            cues.drum_tick = None;
        }
        // Never extend bright percussion or raw meter readings between
        // samples, even if the player loop misses a tick.
        if age >= MAX_BLEND {
            cues.onset = 0.0;
            cues.beat = 0.0;
            cues.bands[2] = 0.0;
            if let Some(stems) = &mut cues.stems {
                stems[0] = 0.0;
            }
        }
        if self.span.is_zero() || age >= self.span || cues == Cues::default() {
            return cues;
        }
        let t = age.as_secs_f32() / self.span.as_secs_f32();
        let lerp = |from: f32, to: f32| from + (to - from) * t;
        for i in 0..2 {
            cues.bands[i] = lerp(self.from.bands[i], self.to.bands[i]);
        }
        cues.bass = lerp(self.from.bass, self.to.bass);
        cues.harmony = lerp(self.from.harmony, self.to.harmony);
        if let (Some(from), Some(to)) = (self.from.stems, &mut cues.stems) {
            for i in 1..4 {
                to[i] = lerp(from[i], to[i]);
            }
        }
        cues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drum_markers_switch_immediately_and_expire_on_late_frames() {
        use crate::reactive::DrumTick;
        let first = Instant::now();
        let second = first + MAX_BLEND;
        let mut interpolator = CueInterpolation::default();
        for (at, marker) in [(first, DrumTick::Up), (second, DrumTick::Down)] {
            interpolator.push(
                at,
                1,
                true,
                Cues {
                    drum_tick: Some(marker),
                    stems: Some([0.0; 4]),
                    ..Cues::default()
                },
            );
            assert_eq!(interpolator.sample(at).drum_tick, Some(marker));
        }
        assert_eq!(interpolator.sample(second + MAX_MARKER_AGE).drum_tick, None);
    }

    #[test]
    fn only_continuous_effects_blend_and_raw_meters_stay_current() {
        let start = Instant::now();
        let mut render = CueInterpolation::default();
        render.push(
            start,
            1,
            true,
            Cues {
                stems: Some([0.0, 0.2, 0.2, 0.2]),
                ..Cues::default()
            },
        );
        let at = start + Duration::from_millis(50);
        let next = Cues {
            stems: Some([0.9, 0.8, 0.8, 0.8]),
            stem_rms: Some([0.02; 4]),
            beat_meter: Some(0.7),
            ..Cues::default()
        };
        render.push(at, 1, true, next);
        let half = render.sample(at + Duration::from_millis(25));
        assert_eq!(half.stems, Some([0.9, 0.5, 0.5, 0.5]));
        assert_eq!(half.stem_rms, next.stem_rms);
        assert_eq!(half.beat_meter, next.beat_meter);
        assert_eq!(
            render.sample(at + MAX_BLEND).stems,
            Some([0.0, 0.8, 0.8, 0.8])
        );
    }

    #[test]
    fn pause_source_changes_and_late_ticks_do_not_echo_old_cues() {
        let start = Instant::now();
        let mut render = CueInterpolation::default();
        let bright = Cues {
            harmony: 0.8,
            ..Cues::default()
        };
        render.push(start, 1, true, bright);
        assert_eq!(render.sample(start), bright);
        assert_eq!(render.sample(start + MAX_GAP), Cues::default());
        render.push(
            start + MAX_BLEND,
            2,
            true,
            Cues {
                harmony: 0.2,
                ..Cues::default()
            },
        );
        assert_eq!(render.sample(start + MAX_BLEND).harmony, 0.2);
        render.push(start + MAX_BLEND, 2, false, bright);
        assert_eq!(render.sample(start + MAX_BLEND), Cues::default());
    }

    #[test]
    fn fallback_and_missing_data_do_not_crossfade_from_unrelated_models() {
        let at = Instant::now();
        let mut render = CueInterpolation::default();
        let stem = Cues {
            stems: Some([0.5; 4]),
            ..Cues::default()
        };
        let mix = Cues {
            stem_fallback: true,
            bass: 0.4,
            ..Cues::default()
        };
        render.push(at, 1, true, stem);
        render.push(at + MAX_BLEND, 1, true, mix);
        assert_eq!(render.sample(at + MAX_BLEND), mix);
        render.push(at + MAX_BLEND * 2, 1, true, Cues::default());
        assert_eq!(render.sample(at + MAX_BLEND * 2), Cues::default());
    }
}
