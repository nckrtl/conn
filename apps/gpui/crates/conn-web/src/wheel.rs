//! Whole-pixel wheel deltas for CEF from fractional trackpad deltas.
//!
//! CEF takes wheel deltas in whole pixels. A trackpad reports fractions, and a slow drag or the
//! tail of a momentum scroll reports many under half a pixel. Rounding each event on its own
//! drops all of them, so the page stops early or stutters. [`WheelAccumulator`] carries the
//! fraction to the next event instead.

use std::time::{Duration, Instant};

/// Where a wheel event sits in its gesture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WheelPhase {
    /// A trackpad gesture began.
    Began,
    /// A gesture or momentum moved, or a mouse wheel turned.
    #[default]
    Changed,
    /// The gesture ended or the system cancelled it.
    Ended,
}

/// Carries each axis's sub-pixel remainder from one wheel event to the next.
#[derive(Clone, Copy, Debug, Default)]
pub struct WheelAccumulator {
    remainder_x: f32,
    remainder_y: f32,
    last_event: Option<Instant>,
}

impl WheelAccumulator {
    /// A pause this long starts a new scroll, so an old remainder never moves the page.
    pub const IDLE_RESET: Duration = Duration::from_millis(250);

    /// Adds a pixel delta and returns the whole pixels to send now.
    ///
    /// The remainder resets when a gesture begins or ends, after [`Self::IDLE_RESET`], and on
    /// an axis whose direction reversed.
    pub fn accumulate(&mut self, dx: f32, dy: f32, phase: WheelPhase, now: Instant) -> (i32, i32) {
        let idle = self
            .last_event
            .is_none_or(|last| now.saturating_duration_since(last) > Self::IDLE_RESET);
        if idle || phase == WheelPhase::Began {
            self.reset();
        }
        self.last_event = Some(now);
        let x = step(&mut self.remainder_x, dx);
        let y = step(&mut self.remainder_y, dy);
        if phase == WheelPhase::Ended {
            self.reset();
        }
        (x, y)
    }

    /// Drops both remainders.
    pub fn reset(&mut self) {
        self.remainder_x = 0.0;
        self.remainder_y = 0.0;
    }
}

/// Adds `delta` to `remainder`, returns the whole pixels and keeps the fraction.
fn step(remainder: &mut f32, delta: f32) -> i32 {
    if !delta.is_finite() {
        return 0;
    }
    if delta * *remainder < 0.0 {
        *remainder = 0.0;
    }
    let total = *remainder + delta;
    // Truncating keeps the remainder's sign the scroll's, so it never pulls the other way.
    let whole = total.trunc();
    *remainder = total - whole;
    whole as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(acc: &mut WheelAccumulator, deltas: &[f32], start: Instant) -> i32 {
        deltas
            .iter()
            .enumerate()
            .map(|(i, dy)| {
                let at = start + Duration::from_millis(8 * i as u64);
                acc.accumulate(0.0, *dy, WheelPhase::Changed, at).1
            })
            .sum()
    }

    #[test]
    fn small_deltas_add_up_instead_of_vanishing() {
        let mut acc = WheelAccumulator::default();
        // Twelve 0.25 px events: rounding each one sends nothing; the page should move 3 px.
        assert_eq!(feed(&mut acc, &[0.25; 12], Instant::now()), 3);
    }

    #[test]
    fn whole_and_fractional_deltas_keep_their_total() {
        let mut acc = WheelAccumulator::default();
        let deltas = [2.5, 2.75, 2.5, -0.0, 1.25];
        assert_eq!(feed(&mut acc, &deltas, Instant::now()), 9);
    }

    #[test]
    fn negative_deltas_accumulate_too() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(feed(&mut acc, &[-0.25; 8], Instant::now()), -2);
    }

    #[test]
    fn a_reversal_drops_the_old_remainder() {
        let mut acc = WheelAccumulator::default();
        let start = Instant::now();
        assert_eq!(
            acc.accumulate(0.0, 0.9, WheelPhase::Changed, start).1,
            0,
            "0.9 px waits"
        );
        let back = acc.accumulate(
            0.0,
            -0.5,
            WheelPhase::Changed,
            start + Duration::from_millis(8),
        );
        assert_eq!(back.1, 0, "the 0.9 px must not cancel the reversal");
        let back = acc.accumulate(
            0.0,
            -0.5,
            WheelPhase::Changed,
            start + Duration::from_millis(16),
        );
        assert_eq!(back.1, -1);
    }

    #[test]
    fn axes_accumulate_separately() {
        let mut acc = WheelAccumulator::default();
        let start = Instant::now();
        let mut total = (0, 0);
        for i in 0..4 {
            let at = start + Duration::from_millis(8 * i);
            let (x, y) = acc.accumulate(0.5, -0.25, WheelPhase::Changed, at);
            total = (total.0 + x, total.1 + y);
        }
        assert_eq!(total, (2, -1));
    }

    #[test]
    fn a_pause_starts_a_new_scroll() {
        let mut acc = WheelAccumulator::default();
        let start = Instant::now();
        acc.accumulate(0.0, 0.8, WheelPhase::Changed, start);
        let later = start + WheelAccumulator::IDLE_RESET + Duration::from_millis(1);
        assert_eq!(acc.accumulate(0.0, 0.3, WheelPhase::Changed, later).1, 0);
    }

    #[test]
    fn gesture_begin_and_end_reset_the_remainder() {
        let mut acc = WheelAccumulator::default();
        let start = Instant::now();
        acc.accumulate(0.0, 0.8, WheelPhase::Changed, start);
        let began = acc.accumulate(
            0.0,
            0.25,
            WheelPhase::Began,
            start + Duration::from_millis(8),
        );
        assert_eq!(began.1, 0, "a new gesture does not inherit 0.8 px");

        let moved = acc.accumulate(
            0.0,
            0.5,
            WheelPhase::Changed,
            start + Duration::from_millis(16),
        );
        assert_eq!(moved.1, 0);
        let ended = acc.accumulate(
            0.0,
            0.5,
            WheelPhase::Ended,
            start + Duration::from_millis(24),
        );
        assert_eq!(ended.1, 1, "the end event still sends what is whole");
        let next = acc.accumulate(
            0.0,
            0.5,
            WheelPhase::Changed,
            start + Duration::from_millis(32),
        );
        assert_eq!(next.1, 0, "nothing carries past the end");
    }

    #[test]
    fn non_finite_deltas_send_nothing() {
        let mut acc = WheelAccumulator::default();
        let now = Instant::now();
        assert_eq!(
            acc.accumulate(f32::NAN, f32::INFINITY, WheelPhase::Changed, now),
            (0, 0)
        );
    }
}
