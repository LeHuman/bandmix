use std::time::{Duration, Instant};

pub(crate) const LOOP_GAP_THRESHOLD: Duration = Duration::from_millis(500);
pub(crate) const STALL_THRESHOLD: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct SlowLoopLog(Option<Instant>);

impl SlowLoopLog {
    const INTERVAL: Duration = Duration::from_secs(10);

    pub(crate) fn should_report(&mut self, now: Instant, elapsed: Duration) -> bool {
        if elapsed < LOOP_GAP_THRESHOLD
            || self
                .0
                .is_some_and(|last| now.duration_since(last) < Self::INTERVAL)
        {
            return false;
        }
        self.0 = Some(now);
        true
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProgressEvent {
    Stalled(Duration),
    Resumed(Duration),
}

#[derive(Default)]
pub(crate) struct ProgressWatch(Option<ProgressSample>);

struct ProgressSample {
    source_id: u64,
    position: Duration,
    since: Instant,
    reported: bool,
}

impl ProgressWatch {
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        sample: Option<(u64, Duration)>,
    ) -> Option<ProgressEvent> {
        let Some((source_id, position)) = sample else {
            self.0 = None;
            return None;
        };
        if let Some(previous) = self.0.as_mut().filter(|p| p.source_id == source_id) {
            let elapsed = now.duration_since(previous.since);
            if previous.position != position {
                let reported = previous.reported;
                previous.position = position;
                previous.since = now;
                previous.reported = false;
                return reported.then_some(ProgressEvent::Resumed(elapsed));
            }
            if !previous.reported && elapsed >= STALL_THRESHOLD {
                previous.reported = true;
                return Some(ProgressEvent::Stalled(elapsed));
            }
        } else {
            self.0 = Some(ProgressSample {
                source_id,
                position,
                since: now,
                reported: false,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_loop_logging_is_thresholded_and_rate_limited() {
        let now = Instant::now();
        let mut limiter = SlowLoopLog::default();
        let fast = LOOP_GAP_THRESHOLD - Duration::from_millis(1);
        assert!(!limiter.should_report(now, fast));
        assert!(limiter.should_report(now, LOOP_GAP_THRESHOLD));
        assert!(!limiter.should_report(now + LOOP_GAP_THRESHOLD, LOOP_GAP_THRESHOLD));
        let later = now + SlowLoopLog::INTERVAL;
        assert!(!limiter.should_report(later, fast));
        assert!(limiter.should_report(later, LOOP_GAP_THRESHOLD));
    }

    #[test]
    fn reports_unchanged_position_once_then_recovery() {
        let now = Instant::now();
        let mut watch = ProgressWatch::default();
        let initial = Some((1, Duration::ZERO));
        assert_eq!(watch.observe(now, initial), None);
        assert_eq!(watch.observe(now + Duration::from_secs(1), initial), None);
        assert_eq!(
            watch.observe(now + STALL_THRESHOLD, initial),
            Some(ProgressEvent::Stalled(STALL_THRESHOLD))
        );
        assert_eq!(watch.observe(now + Duration::from_secs(3), initial), None);
        assert_eq!(
            watch.observe(
                now + Duration::from_secs(4),
                Some((1, Duration::from_secs(1)))
            ),
            Some(ProgressEvent::Resumed(Duration::from_secs(4)))
        );
    }

    #[test]
    fn inactive_sample_and_source_change_restart_the_watch() {
        let now = Instant::now();
        let later = now + STALL_THRESHOLD;
        let mut watch = ProgressWatch::default();
        assert_eq!(watch.observe(now, Some((1, Duration::ZERO))), None);
        assert_eq!(watch.observe(later, None), None);
        assert_eq!(watch.observe(later, Some((1, Duration::ZERO))), None);
        assert_eq!(
            watch.observe(later + STALL_THRESHOLD, Some((2, Duration::ZERO))),
            None
        );
        assert_eq!(
            watch.observe(later + STALL_THRESHOLD * 2, Some((2, Duration::ZERO))),
            Some(ProgressEvent::Stalled(STALL_THRESHOLD))
        );
    }
}
