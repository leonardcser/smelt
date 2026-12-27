//! Keeps a scroll with the view it began in.
//!
//! Terminals report a scroll as separate steps, and a trackpad goes on sending
//! them for a while after the fingers are up. Without this, what shows next
//! under the pointer gets the rest.

use std::time::{Duration, Instant};

use crossterm::event::{MouseEvent, MouseEventKind};

/// The longest pause between two steps of one scroll, which slows down toward
/// its end.
const COAST: Duration = Duration::from_millis(300);

/// Knows which view a scroll belongs to. `T` identifies views.
#[derive(Debug)]
pub struct WheelLatch<T> {
    /// Where the scroll began. `None` when that was in another app.
    over: Option<T>,
    /// The last step, unless the scroll is known to be over.
    last: Option<Instant>,
}

impl<T> Default for WheelLatch<T> {
    fn default() -> Self {
        Self {
            over: None,
            last: None,
        }
    }
}

impl<T: PartialEq> WheelLatch<T> {
    /// The user came from another app, whose scroll may still go on. Call this
    /// when the app takes the terminal and when the terminal gets the focus.
    pub fn enter(&mut self, now: Instant) {
        self.over = None;
        self.last = Some(now);
    }

    /// Whether the app should handle `event`. False for a wheel step of a scroll
    /// that began elsewhere than `over`, the view under the pointer. Pass on all
    /// mouse events: one that is no step means the user's hand is back, which
    /// ends the scroll.
    pub fn admits(&mut self, event: &MouseEvent, now: Instant, over: impl FnOnce() -> T) -> bool {
        if !matches!(
            event.kind,
            MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ) {
            self.last = None;
            return true;
        }
        let over = over();
        let goes_on = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < COAST);
        self.last = Some(now);
        if goes_on {
            return self.over.as_ref() == Some(&over);
        }
        self.over = Some(over);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    struct Hand {
        latch: WheelLatch<char>,
        now: Instant,
    }

    impl Hand {
        fn does(&mut self, kind: MouseEventKind, after_ms: u64, over: char) -> bool {
            self.now += Duration::from_millis(after_ms);
            let event = MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            };
            self.latch.admits(&event, self.now, || over)
        }

        fn scrolls(&mut self, after_ms: u64, over: char) -> bool {
            self.does(MouseEventKind::ScrollDown, after_ms, over)
        }
    }

    fn hand() -> Hand {
        Hand {
            latch: WheelLatch::default(),
            now: Instant::now(),
        }
    }

    #[test]
    fn a_scroll_stays_with_the_view_it_began_in_until_a_pause() {
        let mut hand = hand();
        assert!(hand.scrolls(0, 'a'));
        assert!(!hand.scrolls(200, 'b'));
        assert!(!hand.scrolls(200, 'b'));
        assert!(hand.scrolls(200, 'a'));
        assert!(hand.scrolls(300, 'b'));
        assert!(!hand.scrolls(10, 'a'));
    }

    #[test]
    fn moving_the_pointer_ends_a_scroll() {
        let mut hand = hand();
        assert!(hand.scrolls(0, 'a'));
        assert!(hand.does(MouseEventKind::Moved, 10, 'b'));
        assert!(hand.scrolls(10, 'b'));
    }

    #[test]
    fn a_scroll_from_another_app_is_left_out() {
        let mut hand = hand();
        hand.latch.enter(hand.now);
        assert!(!hand.scrolls(100, 'a'));
        assert!(!hand.scrolls(100, 'a'));
        assert!(hand.scrolls(300, 'a'));
    }
}
