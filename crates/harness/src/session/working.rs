//! How the running turn goes, or how the last one went: its phase, time and
//! token speed.

use protocol::clock::Clock;
use protocol::TurnMeta;
use smelt_transcript::paused_timer::PausedTimer;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the running turn does.
#[derive(Clone, Copy, PartialEq)]
pub enum TurnPhase {
    Working,
    Compacting,
    Retrying { delay: Duration, attempt: u32 },
}

/// What the session does overall, for plugins, UIs and the public status. It
/// takes background work and scheduled continuations into account, so it can
/// remain `Working` between turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkState {
    Idle,
    Working,
    Retrying,
    Paused,
    Busy,
    Done,
    Interrupted,
}

impl WorkState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Retrying => "retrying",
            Self::Paused => "paused",
            Self::Busy => "busy",
            Self::Done => "done",
            Self::Interrupted => "interrupted",
        }
    }
}

pub use super::turn::TurnOutcome;

/// A turn that is currently running.
struct LiveTurn {
    phase: TurnPhase,
    timer: PausedTimer,
    /// Absolute time at which a `Retrying` phase ends. `None` for
    /// other phases.
    retry_deadline: Option<Instant>,
    tps_samples: Vec<f64>,
}

impl LiveTurn {
    fn effective_elapsed(&self, now: Instant) -> Duration {
        self.timer.elapsed_at(now)
    }
}

/// How the last turn went.
struct LastTurn {
    outcome: TurnOutcome,
    elapsed: Duration,
    avg_tps: Option<f64>,
}

pub struct WorkingState {
    live: Option<LiveTurn>,
    last: Option<LastTurn>,
    /// Most recent non-background token speed reported by the engine.
    last_reported_tps: Option<f64>,
    clock: Arc<dyn Clock>,
}

impl WorkingState {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            live: None,
            last: None,
            last_reported_tps: None,
            clock,
        }
    }

    /// Starts a turn, or moves the one that runs to `phase`.
    pub fn begin(&mut self, phase: TurnPhase) {
        self.enter(phase, Duration::ZERO);
    }

    /// Goes on with the time of the last turn, if none runs.
    pub(crate) fn continue_from_last(&mut self, phase: TurnPhase) {
        let elapsed = self.last.as_ref().map(|last| last.elapsed);
        self.enter(phase, elapsed.unwrap_or_default());
    }

    /// Moves the running turn to `phase`, or starts one that took `elapsed` so
    /// far.
    fn enter(&mut self, phase: TurnPhase, elapsed: Duration) {
        let now = self.clock.instant_now();
        let live = self.live.get_or_insert_with(|| LiveTurn {
            phase,
            timer: PausedTimer::with_elapsed(now, elapsed),
            retry_deadline: None,
            tps_samples: Vec::new(),
        });
        live.phase = phase;
        live.retry_deadline = retry_deadline_for(phase, now);
        self.last = None;
    }

    /// Ends the running turn. Without one, only the outcome of the last turn
    /// changes.
    pub fn finish(&mut self, outcome: TurnOutcome) -> TurnMeta {
        let now = self.clock.instant_now();
        let (elapsed, avg_tps) = match (self.live.take(), &self.last) {
            (Some(live), _) => (live.effective_elapsed(now), avg(&live.tps_samples)),
            (None, Some(last)) => (last.elapsed, last.avg_tps),
            (None, None) => (Duration::ZERO, None),
        };
        self.last_reported_tps = avg_tps.or(self.last_reported_tps);
        self.last = Some(LastTurn {
            outcome,
            elapsed,
            avg_tps,
        });
        turn_meta_for(outcome, elapsed, avg_tps, self.last_reported_tps)
    }

    /// Take up a turn of an earlier process as the latest one here.
    pub fn restore(&mut self, outcome: TurnOutcome, elapsed: Duration) {
        self.last = Some(LastTurn {
            outcome,
            elapsed,
            avg_tps: None,
        });
    }

    pub fn clear(&mut self) {
        self.live = None;
        self.last = None;
        self.last_reported_tps = None;
    }

    /// Whether a turn runs.
    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }

    pub fn is_compacting(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| matches!(live.phase, TurnPhase::Compacting))
    }

    /// Engine-only view of the live turn. Returns `None` when no live
    /// turn is running - the caller layers the busy stack on top to
    /// decide `Idle` / `Busy` / `Done` / `Interrupted`.
    pub fn engine_state(&self) -> Option<WorkState> {
        let live = self.live.as_ref()?;
        if live.timer.is_paused() {
            return Some(WorkState::Paused);
        }
        let now = self.clock.instant_now();
        Some(match live.phase {
            TurnPhase::Retrying { .. } if retry_remaining_at(live, now).is_some() => {
                WorkState::Retrying
            }
            TurnPhase::Working | TurnPhase::Compacting | TurnPhase::Retrying { .. } => {
                WorkState::Working
            }
        })
    }

    pub fn phase_label(&self) -> Option<&'static str> {
        let live = self.live.as_ref()?;
        if live.timer.is_paused() {
            return Some("paused");
        }
        let now = self.clock.instant_now();
        Some(match live.phase {
            TurnPhase::Working => "working",
            TurnPhase::Compacting => "compacting",
            TurnPhase::Retrying { .. } if retry_remaining_at(live, now).is_some() => "retrying",
            TurnPhase::Retrying { .. } => "working",
        })
    }

    /// The attempt that a retry waits for, and how many milliseconds longer.
    pub(crate) fn retry_info(&self) -> Option<(u32, u64)> {
        let live = self.live.as_ref()?;
        match live.phase {
            TurnPhase::Retrying { attempt, .. } => {
                let remaining = retry_remaining_at(live, self.clock.instant_now())?;
                Some((attempt, remaining.as_millis() as u64))
            }
            _ => None,
        }
    }

    /// Outcome of the last turn, while none runs.
    pub fn last_outcome(&self) -> Option<TurnOutcome> {
        if self.live.is_some() {
            return None;
        }
        self.last.as_ref().map(|l| l.outcome)
    }

    pub(crate) fn record_tokens_per_sec(&mut self, tps: f64) {
        if let Some(live) = self.live.as_mut() {
            live.tps_samples.push(tps);
            self.last_reported_tps = avg(&live.tps_samples);
        }
    }

    /// Token speed to show. While a new turn is running but has
    /// not reported a sample yet, keep showing the most recent observed value
    /// instead of dropping the segment.
    pub fn display_tps(&self) -> Option<f64> {
        if let Some(live) = self.live.as_ref() {
            return avg(&live.tps_samples).or(self.last_reported_tps);
        }
        self.last
            .as_ref()
            .and_then(|last| last.avg_tps)
            .or(self.last_reported_tps)
    }

    /// How long the running turn takes, or the last one took. Pauses do not
    /// count.
    pub fn elapsed(&self) -> Option<Duration> {
        if let Some(live) = self.live.as_ref() {
            Some(live.effective_elapsed(self.clock.instant_now()))
        } else {
            self.last.as_ref().map(|l| l.elapsed)
        }
    }

    /// Toggle the paused state on the live turn (if any). While paused,
    /// its time stands still. Idempotent.
    pub(crate) fn set_paused(&mut self, paused: bool) {
        let now = self.clock.instant_now();
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if paused {
            live.timer.pause(now);
        } else {
            live.timer.resume(now);
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn turn_meta(&self) -> Option<TurnMeta> {
        if let Some(live) = self.live.as_ref() {
            let avg_tps = avg(&live.tps_samples);
            return Some(turn_meta_for(
                TurnOutcome::Complete,
                live.effective_elapsed(self.clock.instant_now()),
                avg_tps,
                avg_tps.or(self.last_reported_tps),
            ));
        }
        self.last.as_ref().map(|last| {
            turn_meta_for(
                last.outcome,
                last.elapsed,
                last.avg_tps,
                last.avg_tps.or(self.last_reported_tps),
            )
        })
    }

    /// Start on a session just opened, whose latest turn left `meta`. Only its
    /// token speed still shows: the turn did not run here.
    pub fn open_session(&mut self, meta: Option<&TurnMeta>) {
        self.clear();
        self.last_reported_tps = meta.and_then(shown_tps);
    }

    pub(crate) fn restore_from_turn_meta(&mut self, meta: &TurnMeta) {
        self.live = None;
        self.last_reported_tps = shown_tps(meta);
        self.last = Some(LastTurn {
            outcome: if meta.interrupted {
                TurnOutcome::Cancelled
            } else {
                TurnOutcome::Complete
            },
            elapsed: Duration::from_millis(meta.elapsed_ms),
            avg_tps: meta.avg_tps,
        });
    }
}

/// The token speed shown when the turn of `meta` ended.
fn shown_tps(meta: &TurnMeta) -> Option<f64> {
    meta.display_tps.or(meta.avg_tps)
}

fn turn_meta_for(
    outcome: TurnOutcome,
    elapsed: Duration,
    avg_tps: Option<f64>,
    display_tps: Option<f64>,
) -> TurnMeta {
    TurnMeta {
        elapsed_ms: elapsed.as_millis() as u64,
        avg_tps,
        display_tps,
        interrupted: outcome.is_interrupted(),
    }
}

fn retry_deadline_for(phase: TurnPhase, now: Instant) -> Option<Instant> {
    match phase {
        TurnPhase::Retrying { delay, .. } => Some(now + delay),
        _ => None,
    }
}

fn retry_remaining_at(live: &LiveTurn, now: Instant) -> Option<Duration> {
    let TurnPhase::Retrying { delay, .. } = live.phase else {
        return None;
    };
    let remaining = live
        .retry_deadline
        .map(|t| t.saturating_duration_since(now))
        .unwrap_or(delay);
    (!remaining.is_zero()).then_some(remaining)
}

fn avg(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    Some(samples.iter().sum::<f64>() / samples.len() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::clock::VirtualClock;
    use std::time::SystemTime;

    /// Build a `WorkingState` whose time advances only via `clock.advance`.
    /// Returning the clock lets each test drive it directly - the determinism
    /// property under test is "tick the clock, observe the state move."
    fn fixture() -> (Arc<VirtualClock>, WorkingState) {
        let clock = Arc::new(VirtualClock::new(Instant::now(), SystemTime::now()));
        let state = WorkingState::new(Arc::clone(&clock) as Arc<dyn Clock>);
        (clock, state)
    }

    #[test]
    fn avg_computes_arithmetic_mean() {
        assert_eq!(avg(&[1.0, 2.0, 3.0]), Some(2.0));
        assert_eq!(avg(&[5.0]), Some(5.0));
    }

    #[test]
    fn compacting_is_live_working_without_resetting_elapsed() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        clock.advance(Duration::from_millis(500));
        s.begin(TurnPhase::Compacting);

        assert_eq!(s.engine_state(), Some(WorkState::Working));
        assert_eq!(s.phase_label(), Some("compacting"));
        assert_eq!(s.elapsed(), Some(Duration::from_millis(500)));
    }

    #[test]
    fn begin_clears_archived_last_turn() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        clock.advance(Duration::from_millis(5));
        s.finish(TurnOutcome::Complete);
        assert!(s.turn_meta().is_some());
        clock.advance(Duration::from_millis(5));
        s.begin(TurnPhase::Working);
        let meta = s.turn_meta().unwrap();
        assert!(!meta.interrupted);
        assert!(meta.avg_tps.is_none());
    }

    #[test]
    fn continue_from_last_carries_elapsed_without_counting_idle_gap() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        clock.advance(Duration::from_millis(750));
        s.finish(TurnOutcome::Complete);
        assert_eq!(s.elapsed(), Some(Duration::from_millis(750)));

        clock.advance(Duration::from_millis(1200));
        s.continue_from_last(TurnPhase::Working);
        assert_eq!(s.elapsed(), Some(Duration::from_millis(750)));

        clock.advance(Duration::from_millis(250));
        assert_eq!(s.elapsed(), Some(Duration::from_millis(1000)));
    }

    #[test]
    fn finish_archives_outcome_and_clears_live() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        s.record_tokens_per_sec(10.0);
        s.record_tokens_per_sec(30.0);
        clock.advance(Duration::from_millis(5));
        s.finish(TurnOutcome::Complete);
        assert!(!s.is_live());
        let meta = s.turn_meta().unwrap();
        assert!(!meta.interrupted);
        assert_eq!(meta.avg_tps, Some(20.0));
    }

    #[test]
    fn finish_cancelled_sets_interrupted_flag() {
        let (_clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        s.finish(TurnOutcome::Cancelled);
        let meta = s.turn_meta().unwrap();
        assert!(meta.interrupted);
    }

    #[test]
    fn finish_without_live_archives_zero_elapsed() {
        let (_clock, mut s) = fixture();
        s.finish(TurnOutcome::Complete);
        let meta = s.turn_meta().unwrap();
        assert_eq!(meta.elapsed_ms, 0);
        assert!(meta.avg_tps.is_none());
    }

    #[test]
    fn clear_drops_both_live_and_last() {
        let (_clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        s.record_tokens_per_sec(10.0);
        s.finish(TurnOutcome::Complete);
        s.clear();
        assert!(!s.is_live());
        assert!(s.turn_meta().is_none());
        assert!(s.elapsed().is_none());
        assert!(s.display_tps().is_none());
    }

    #[test]
    fn record_tokens_per_sec_only_applies_while_live() {
        let (_clock, mut s) = fixture();
        s.record_tokens_per_sec(99.0); // dropped - no live turn
        s.begin(TurnPhase::Working);
        s.record_tokens_per_sec(1.0);
        s.record_tokens_per_sec(3.0);
        let meta = s.turn_meta().unwrap();
        assert_eq!(meta.avg_tps, Some(2.0));
        assert_eq!(s.display_tps(), Some(2.0));
    }

    #[test]
    fn display_tps_survives_new_turn_until_new_sample() {
        let (_clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        s.record_tokens_per_sec(10.0);
        s.record_tokens_per_sec(30.0);
        s.finish(TurnOutcome::Complete);
        assert_eq!(s.display_tps(), Some(20.0));

        s.begin(TurnPhase::Working);
        assert_eq!(s.display_tps(), Some(20.0));
        assert!(s.turn_meta().unwrap().avg_tps.is_none());

        s.record_tokens_per_sec(50.0);
        assert_eq!(s.display_tps(), Some(50.0));
    }

    #[test]
    fn restore_from_turn_meta_uses_display_tps_snapshot() {
        let (_clock, mut s) = fixture();
        let meta = TurnMeta {
            elapsed_ms: 200,
            avg_tps: None,
            display_tps: Some(18.0),
            interrupted: false,
        };

        s.restore_from_turn_meta(&meta);

        assert_eq!(s.turn_meta().unwrap().avg_tps, None);
        assert_eq!(s.display_tps(), Some(18.0));
    }

    #[test]
    fn pause_resume_excludes_paused_window_from_elapsed() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        clock.advance(Duration::from_millis(100));
        s.set_paused(true);
        clock.advance(Duration::from_millis(400));
        // Frozen elapsed while paused.
        assert_eq!(s.elapsed(), Some(Duration::from_millis(100)));
        s.set_paused(false);
        clock.advance(Duration::from_millis(200));
        // After resume, elapsed = 100ms pre-pause + 200ms post-resume.
        assert_eq!(s.elapsed(), Some(Duration::from_millis(300)));
    }

    #[test]
    fn restore_from_turn_meta_archives_done_outcome() {
        let (_clock, mut s) = fixture();
        let meta = TurnMeta {
            elapsed_ms: 1500,
            avg_tps: Some(42.0),
            display_tps: Some(42.0),
            interrupted: false,
        };
        s.restore_from_turn_meta(&meta);
        assert!(!s.is_live());
        let round = s.turn_meta().unwrap();
        assert_eq!(round.elapsed_ms, 1500);
        assert_eq!(round.avg_tps, Some(42.0));
        assert_eq!(s.display_tps(), Some(42.0));
        assert!(!round.interrupted);
    }

    #[test]
    fn engine_state_retrying_after_begin_retrying() {
        let (_clock, mut s) = fixture();
        s.begin(TurnPhase::Retrying {
            delay: Duration::from_secs(2),
            attempt: 1,
        });
        assert_eq!(s.engine_state(), Some(WorkState::Retrying));
    }

    #[test]
    fn retry_info_reports_attempt_and_remaining() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Retrying {
            delay: Duration::from_secs(5),
            attempt: 3,
        });
        let (attempt, remaining_ms) = s.retry_info().expect("retry info");
        assert_eq!(attempt, 3);
        assert_eq!(remaining_ms, 5000);
        clock.advance(Duration::from_secs(2));
        let (_, remaining_ms) = s.retry_info().expect("retry info");
        assert_eq!(remaining_ms, 3000);
    }

    #[test]
    fn retry_countdown_expires_back_to_working() {
        let (clock, mut s) = fixture();
        s.begin(TurnPhase::Retrying {
            delay: Duration::from_millis(500),
            attempt: 1,
        });

        assert_eq!(s.engine_state(), Some(WorkState::Retrying));
        assert_eq!(s.phase_label(), Some("retrying"));
        assert!(s.retry_info().is_some());

        clock.advance(Duration::from_millis(500));

        assert_eq!(s.engine_state(), Some(WorkState::Working));
        assert_eq!(s.phase_label(), Some("working"));
        assert!(s.retry_info().is_none());
    }

    #[test]
    fn retry_info_none_when_working() {
        let (_clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        assert!(s.retry_info().is_none());
    }

    #[test]
    fn last_outcome_cancelled_after_finish_cancelled() {
        let (_clock, mut s) = fixture();
        s.begin(TurnPhase::Working);
        s.finish(TurnOutcome::Cancelled);
        assert_eq!(s.last_outcome(), Some(TurnOutcome::Cancelled));
    }
}
