//! The Keeper's restart policy: when an exited Instance comes back (ADR 0002).
//!
//! Pure domain logic — no Docker, no HTTP. The application layer
//! (`application/keeper.rs`) drives it against the containers actually
//! running on a Machine; nothing here touches them.

use std::time::{Duration, Instant};

/// Back-off cap for restarting an exited Instance (ADR 0002).
const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// An Instance running this long continuously resets the back-off.
const STABLE_RESET: Duration = Duration::from_secs(60);

/// The restart policy of one Service's Instance: how many restarts have been
/// performed in the current failure episode, and what was last observed or
/// done. Resets after stable running (ADR 0002).
#[derive(Debug, Default)]
pub struct RestartTracker {
    /// Starts that failed or were followed by an exit in the current failure
    /// episode; sets the back-off and resets after stable running.
    attempts: u32,
    /// Every restart performed, for the operator to see; never resets.
    restarts: u32,
    /// What was last observed or done; `None` until first observation.
    stage: Option<Stage>,
}

#[derive(Debug)]
enum Stage {
    /// First seen running at this instant; used for the stability reset.
    Running(Instant),
    /// Exited; waiting until this instant before restarting (back-off).
    WaitingBackoff(Instant),
    /// A start was issued; outcome unknown until the next observation.
    Started,
}

/// What the reconciliation loop should do with one Instance, decided from
/// what the Keeper last saw and what it sees now.
#[derive(Debug, PartialEq)]
pub enum RestartAction {
    /// Running stably: reset the back-off, keep running.
    Stable,
    /// Running, with no back-off to reset yet: keep running.
    Running,
    /// Exited and the back-off has not expired yet: wait.
    WaitingBackoff { delay: Duration },
    /// Exited and the back-off has expired: restart now.
    Restart,
}

impl RestartTracker {
    /// Every restart performed on this Service's Instance.
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// Decide what to do with an Instance that is running right now.
    pub fn observe_running(&mut self, now: Instant) -> RestartAction {
        let since = match self.stage {
            Some(Stage::Running(since)) => since,
            _ => now,
        };
        self.stage = Some(Stage::Running(since));
        if self.attempts > 0 && now.duration_since(since) >= STABLE_RESET {
            self.attempts = 0;
            return RestartAction::Stable;
        }
        RestartAction::Running
    }

    /// Decide what to do with an Instance that has exited. Returns whether a
    /// restart should be issued now; the caller performs it and records the
    /// attempt with [`RestartTracker::record_restart`].
    pub fn observe_exited(&mut self, now: Instant) -> RestartAction {
        match &self.stage {
            Some(Stage::WaitingBackoff(until)) if now >= *until => RestartAction::Restart,
            // Already waiting: the deadline stays where it was. Pushing it out
            // on every observation would never let it expire — the Keeper
            // observes far more often than the back-off is long.
            Some(Stage::WaitingBackoff(until)) => RestartAction::WaitingBackoff {
                delay: *until - now,
            },
            _ => {
                // A new failure (or a first sight of an exited container):
                // schedule the restart with back-off.
                let delay = self.backoff_delay();
                self.stage = Some(Stage::WaitingBackoff(now + delay));
                RestartAction::WaitingBackoff { delay }
            }
        }
    }

    /// Record that a restart was issued for an exited Instance.
    pub fn record_restart(&mut self) {
        self.attempts += 1;
        self.restarts += 1;
        self.stage = Some(Stage::Started);
    }

    /// Record that a new Instance was created (fresh start, no history).
    pub fn record_created(&mut self) {
        self.stage = Some(Stage::Started);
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
            RestartAction::WaitingBackoff {
                delay: Duration::from_secs(1)
            }
        );
        // Still within the back-off window: wait, and the deadline does not
        // move (the remaining wait shrinks).
        assert_eq!(
            tracker.observe_exited(now + Duration::from_millis(500)),
            RestartAction::WaitingBackoff {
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
            RestartAction::WaitingBackoff {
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
            RestartAction::WaitingBackoff {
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
            tracker.observe_running(now + Duration::from_secs(secs));
            assert_eq!(tracker.backoff_delay(), Duration::from_secs(4), "{secs}");
        }
        assert_eq!(
            tracker.observe_running(now + STABLE_RESET),
            RestartAction::Stable
        );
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
    fn created_instance_starts_with_no_history() {
        let mut tracker = RestartTracker::default();
        tracker.record_created();
        assert_eq!(tracker.restarts(), 0);
        // A failure right after creation uses the first back-off step.
        assert_eq!(
            tracker.observe_exited(Instant::now()),
            RestartAction::WaitingBackoff {
                delay: Duration::from_secs(1)
            }
        );
    }
}
