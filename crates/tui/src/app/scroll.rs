//! Wheel gestures choose a distance. Wheel and Lua pans deliver it in visual rows.
use crate::smelt_edit::WinId;
use std::time::{Duration, Instant};

pub(crate) struct WheelSettings {
    pub lines: u16,
    pub max_lines: u16,
    pub smooth_ms: u16,
}

struct WheelGesture {
    window: WinId,
    direction: isize,
    last: Instant,
    extra: f64,
    remainder: f64,
}

impl WheelGesture {
    fn rows(&mut self, now: Instant, settings: &WheelSettings) -> isize {
        const BATCH_MS: f64 = 5.0;
        const FLICK_MS: f64 = 20.0;
        const READING_MS: f64 = 80.0;

        let gap_ms = now.duration_since(self.last).as_secs_f64() * 1000.0;
        self.last = now;
        // Dense reports can be one notch or a drained batch. Taper back to the
        // base distance rather than multiplying already accelerated input.
        let speed = (READING_MS - gap_ms) / (READING_MS - FLICK_MS);
        let limit = (gap_ms - BATCH_MS) / (FLICK_MS - BATCH_MS);
        let target = speed.min(limit) * f64::from(settings.max_lines - settings.lines);
        if target <= 0.0 {
            self.extra = 0.0;
            self.remainder = 0.0;
            return settings.lines as isize;
        }

        // Ease into a flick, but slow down immediately for corrections.
        self.extra = ((self.extra + target) * 0.5).min(target);
        let rows = self.extra + self.remainder;
        self.remainder = rows.fract();
        settings.lines as isize + rows as isize
    }
}

struct PanMotion {
    window: WinId,
    start: Instant,
    duration_ms: u16,
    rows: isize,
    sent: isize,
}

impl PanMotion {
    // Round cumulative movement, not individual frames, so slow frames lose no rows.
    fn advance(&mut self, now: Instant) -> isize {
        let ms = now
            .duration_since(self.start)
            .as_millis()
            .min(self.duration_ms.into());
        let total = (self.rows as i128 * ms as i128 / i128::from(self.duration_ms)) as isize;
        let delta = total - self.sent;
        self.sent = total;
        delta
    }

    fn next_delay(&self, now: Instant) -> Duration {
        let next = self.sent.unsigned_abs() as u128 + 1;
        let ms = (next * u128::from(self.duration_ms)).div_ceil(self.rows.unsigned_abs() as u128);
        let due = self.start + Duration::from_millis(ms as u64);
        due.saturating_duration_since(now)
            .max(Duration::from_millis(16))
    }
}

#[derive(Default)]
pub(super) struct ScrollState {
    gesture: Option<WheelGesture>,
    motions: Vec<PanMotion>,
}

impl ScrollState {
    pub(super) fn cancel(&mut self) {
        self.gesture = None;
        self.motions.clear();
    }

    pub(super) fn cancel_window(&mut self, window: WinId) {
        if self.gesture.as_ref().is_some_and(|g| g.window == window) {
            self.gesture = None;
        }
        self.motions.retain(|m| m.window != window);
    }

    pub(super) fn wheel(
        &mut self,
        window: WinId,
        direction: isize,
        now: Instant,
        settings: &WheelSettings,
    ) -> isize {
        let rows = match &mut self.gesture {
            Some(g) if g.window == window && g.direction == direction => g.rows(now, settings),
            previous => {
                // Take over this window and stop the previous gesture, not unrelated Lua pans.
                self.motions.retain(|m| {
                    m.window != window && previous.as_ref().is_none_or(|g| m.window != g.window)
                });
                *previous = Some(WheelGesture {
                    window,
                    direction,
                    last: now,
                    extra: 0.0,
                    remainder: 0.0,
                });
                settings.lines as isize
            }
        };
        self.pan(window, direction * rows, settings.smooth_ms, now)
    }

    pub(super) fn relative(
        &mut self,
        window: WinId,
        rows: isize,
        duration_ms: u16,
        now: Instant,
    ) -> isize {
        if self.gesture.as_ref().is_some_and(|g| g.window == window) {
            self.cancel_window(window);
        }
        self.pan(window, rows, duration_ms, now)
    }

    fn pan(&mut self, window: WinId, rows: isize, duration_ms: u16, now: Instant) -> isize {
        // Retarget from the visible position. Only elapsed rows are due now.
        let mut due = 0;
        let mut distance = rows;
        if let Some(i) = self.motions.iter().position(|m| m.window == window) {
            let mut motion = self.motions.swap_remove(i);
            if motion.rows.signum() == rows.signum() {
                due = motion.advance(now);
                distance = distance.saturating_add(motion.rows - motion.sent);
            }
        }
        if duration_ms == 0 {
            return due.saturating_add(distance);
        }
        let first = rows.signum();
        if distance != first {
            self.motions.push(PanMotion {
                window,
                start: now,
                duration_ms,
                rows: distance - first,
                sent: 0,
            });
        }
        due.saturating_add(first)
    }

    pub(super) fn next_delay(&self, now: Instant) -> Option<Duration> {
        self.motions
            .iter()
            .map(|motion| motion.next_delay(now))
            .min()
    }
}

impl super::TuiApp {
    pub(super) fn advance_scroll(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let mut motions = std::mem::take(&mut self.scroll.motions);
        motions.retain_mut(|motion| {
            let window = motion.window;
            if self.ui.win(window).is_none() {
                return false;
            }
            let rows = motion.advance(now);
            if rows != 0 {
                if !self.pan_window(window, rows, "scroll_frame") {
                    return false;
                }
                if !self
                    .scroll
                    .gesture
                    .as_ref()
                    .is_some_and(|g| g.window == window)
                {
                    crate::lua::ui_ops::acknowledge_view(self, window);
                }
                changed = true;
            }
            motion.sent != motion.rows
        });
        self.scroll.motions = motions;
        changed
    }
}
