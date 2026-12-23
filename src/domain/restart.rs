//! The Keeper's restart policy: when an exited Instance comes back (ADR 0002).
//!
//! Pure domain logic — no runc, no HTTP. The application layer
//! (`application/keeper/`) drives it against the containers actually
//! running on a Machine; nothing here touches them.

use std::time::{Duration, Instant};

/// Back-off cap for restarting an exited Instance (ADR 0002).
const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// An Instance running this long continuously resets the back-off.
const STABLE_RESET: Duration = Duration::from_secs(60);

/// The restart policy of one Service's Instance: how many starts have gone wrong
/// in the current failure episode, and what was last observed. Kept in the
/// Keeper's memory, for as long as the Service's declaration stays the same.
#[derive(Debug, Default)]
pub struct RestartTracker {
    /// Starts that failed or were followed by an exit in the current failure
    /// episode; sets the back-off and resets after stable running.
    attempts: u32,
    /// Every restart attempted, whether or not the Instance then started, for
    /// the operator to see. Stable running does not reset it.
    restarts: u32,
    /// What was last observed; `None` before the first observation and after
    /// each start, whose outcome only the next observation tells.
    stage: Option<Stage>,
}

#[derive(Debug)]
enum Stage {
    /// First seen running at this instant; used for the stability reset.
    Running(Instant),
    /// Exited; waiting until this instant before restarting (back-off).
    WaitingBackoff(Instant),
}

/// What to do with an Instance that has exited.
#[derive(Debug, PartialEq)]
pub enum RestartAction {
    /// The back-off has not expired yet: wait this much longer.
    Wait { delay: Duration },
    /// The back-off has expired: restart now.
    Restart,
}

impl RestartTracker {
    /// Every restart attempted on this Service's Instance.
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// Take note that the Instance is running right now. Returns whether it has
    /// just run stably for long enough to reset the back-off.
    pub fn observe_running(&mut self, now: Instant) -> bool {
        let since = match self.stage {
            Some(Stage::Running(since)) => since,
            _ => now,
        };
        self.stage = Some(Stage::Running(since));
        let resets = self.attempts > 0 && now.duration_since(since) >= STABLE_RESET;
        if resets {
            self.attempts = 0;
        }
        resets
    }

    /// Decide what to do with an Instance that has exited. The caller performs
    /// the restart and records it with [`RestartTracker::record_restart`].
    pub fn observe_exited(&mut self, now: Instant) -> RestartAction {
        match &self.stage {
            Some(Stage::WaitingBackoff(until)) if now >= *until => RestartAction::Restart,
            // Already waiting: the deadline stays where it was. Pushing it out
            // on every observation would never let it expire — the Keeper
            // observes far more often than the back-off is long.
            Some(Stage::WaitingBackoff(until)) => RestartAction::Wait {
                delay: *until - now,
            },
            _ => {
                // A new failure (or a first sight of an exited container):
                // schedule the restart with back-off.
                let delay = self.backoff_delay();
                self.stage = Some(Stage::WaitingBackoff(now + delay));
                RestartAction::Wait { delay }
            }
        }
    }

    /// Record that a restart is being attempted for an exited Instance.
    pub fn record_restart(&mut self) {
        self.attempts += 1;
        self.restarts += 1;
        self.stage = None;
    }

    /// Record that a new Instance was created. Earlier failures still count
    /// towards the back-off: only stable running shows they are over.
    pub fn record_created(&mut self) {
        self.stage = None;
    }

    /// Record that an Instance could not be created (its image cannot be
    /// pulled, say). Returns how long to wait before trying again.
    pub fn record_create_failed(&mut self, now: Instant) -> Duration {
        let delay = self.backoff_delay();
        self.attempts += 1;
        self.stage = Some(Stage::WaitingBackoff(now + delay));
        delay
    }

    /// Whether the back-off still forbids another start.
    pub fn is_backing_off(&self, now: Instant) -> bool {
        matches!(self.stage, Some(Stage::WaitingBackoff(until)) if now < until)
    }

    /// 1 s, doubling, capped at 30 s.
    fn backoff_delay(&self) -> Duration {
        let secs = 2u64
            .saturating_pow(self.attempts.min(16))
            .min(BACKOFF_CAP.as_secs());
        Duration::from_secs(secs.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let mut tracker = RestartTracker::default();
        assert_eq!(tracker.backoff_delay(), Duration::from_secs(1));
        for expected in [2, 4, 8, 16, 30] {
            tracker.record_restart();
            assert_eq!(tracker.backoff_delay(), Duration::from_secs(expected));
        }
        // Capped: further attempts do not grow the delay.
        for _ in 0..95 {
            tracker.record_restart();
        }
        assert_eq!(tracker.backoff_delay(), Duration::from_secs(30));
    }

    #[test]
    fn exited_instance_waits_then_restarts() {
        let mut tracker = RestartTracker::default();
        let now = Instant::now();

        // First sight of an exited container: schedule with 1 s back-off.
        assert_eq!(
            tracker.observe_exited(now),
            RestartAction::Wait {
                delay: Duration::from_secs(1)
            }
        );
        // Still within the back-off window: wait, and the deadline does not
        // move (the remaining wait shrinks).
        assert_eq!(
            tracker.observe_exited(now + Duration::from_millis(500)),
            RestartAction::Wait {
                delay: Duration::from_millis(500)
            }
        );
        // Back-off expired: restart.
        assert_eq!(
            tracker.observe_exited(now + Duration::from_secs(2)),
            RestartAction::Restart
        );

        tracker.record_restart();
        assert_eq!(tracker.restarts(), 1);
        // Next failure waits longer (2 s), then restarts when due.
        let later = now + Duration::from_secs(2);
        assert_eq!(
            tracker.observe_exited(later),
            RestartAction::Wait {
                delay: Duration::from_secs(2)
            }
        );
        assert_eq!(
            tracker.observe_exited(later + Duration::from_secs(2)),
            RestartAction::Restart
        );
    }

    #[test]
    fn observing_often_does_not_postpone_the_restart() {
        // The Keeper observes every second while the back-off is longer than
        // that; each observation must not push the deadline out again, or the
        // restart never happens.
        let mut tracker = RestartTracker::default();
        let now = Instant::now();
        tracker.record_restart();
        tracker.record_restart();
        assert_eq!(
            tracker.observe_exited(now),
            RestartAction::Wait {
                delay: Duration::from_secs(4)
            }
        );
        let mut restarted = false;
        for secs in 1..=4 {
            if tracker.observe_exited(now + Duration::from_secs(secs)) == RestartAction::Restart {
                restarted = true;
                assert_eq!(secs, 4, "restart came at the wrong second");
            }
        }
        assert!(restarted, "the back-off never expired");
    }

    #[test]
    fn stable_running_resets_the_back_off() {
        // The Keeper observes every second; the window is measured from when
        // the Instance was first seen running, not from the last observation.
        let mut tracker = RestartTracker::default();
        let now = Instant::now();
        tracker.record_restart();
        tracker.record_restart();
        for secs in 0..60 {
            assert!(!tracker.observe_running(now + Duration::from_secs(secs)));
            assert_eq!(tracker.backoff_delay(), Duration::from_secs(4), "{secs}");
        }
        assert!(tracker.observe_running(now + STABLE_RESET));
        assert_eq!(tracker.backoff_delay(), Duration::from_secs(1));
        // The count an operator sees is not part of the back-off.
        assert_eq!(tracker.restarts(), 2);
    }

    #[test]
    fn a_failed_creation_backs_off_without_counting_as_a_restart() {
        let mut tracker = RestartTracker::default();
        let now = Instant::now();
        assert!(!tracker.is_backing_off(now));
        assert_eq!(tracker.record_create_failed(now), Duration::from_secs(1));
        assert!(tracker.is_backing_off(now));
        let later = now + Duration::from_secs(1);
        assert!(!tracker.is_backing_off(later));
        assert_eq!(tracker.record_create_failed(later), Duration::from_secs(2));
        assert_eq!(tracker.restarts(), 0);
    }

    #[test]
    fn creating_an_instance_does_not_reset_the_back_off() {
        let mut tracker = RestartTracker::default();
        let now = Instant::now();
        tracker.record_create_failed(now);
        tracker.record_create_failed(now);
        tracker.record_created();
        assert!(!tracker.is_backing_off(now));
        assert_eq!(
            tracker.observe_exited(now),
            RestartAction::Wait {
                delay: Duration::from_secs(4)
            }
        );
    }

    #[test]
    fn created_instance_starts_with_no_history() {
        let mut tracker = RestartTracker::default();
        tracker.record_created();
        assert_eq!(tracker.restarts(), 0);
        // A failure right after creation uses the first back-off step.
        assert_eq!(
            tracker.observe_exited(Instant::now()),
            RestartAction::Wait {
                delay: Duration::from_secs(1)
            }
        );
    }
}
