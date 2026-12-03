//! The latest offscreen frame CEF painted, kept in one reused buffer.
//!
//! CEF's CPU `on_paint` gives the full BGRA frame. Each paint copies all of it into
//! [`FrameStore`]'s buffer, reusing the buffer's memory when the host has not taken it. The
//! host takes the buffer with [`FrameStore::take_if_newer`], which moves it out without a copy.
//!
//! The store never applies CEF's dirty rectangles alone. They are relative to Chromium's
//! previous capture, and Chromium can drop a capture before `on_paint` without telling CEF's
//! CPU path. The buffer may then miss changes the dirty rectangles do not cover.

// The store is only painted into on macOS; tests drive it everywhere.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::FrameSnapshot;
use std::time::Duration;

/// The paint rate a view starts at, and the rate used when the display's is unknown.
pub const DEFAULT_FRAME_RATE: i32 = 60;
/// The highest paint rate asked of CEF: a ProMotion display's.
pub const MAX_FRAME_RATE: i32 = 120;

/// The paint rate that matches a display refreshing every `interval`: its rate in hertz, rounded,
/// within [`DEFAULT_FRAME_RATE`]..=[`MAX_FRAME_RATE`]; [`DEFAULT_FRAME_RATE`] when it is unknown.
#[must_use]
pub fn frame_rate_for_refresh_interval(interval: Option<Duration>) -> i32 {
    let Some(seconds) = interval.map(|i| i.as_secs_f64()).filter(|s| *s > 0.0) else {
        return DEFAULT_FRAME_RATE;
    };
    let hertz = (1.0 / seconds).round();
    if !hertz.is_finite() {
        return DEFAULT_FRAME_RATE;
    }
    (hertz as i32).clamp(DEFAULT_FRAME_RATE, MAX_FRAME_RATE)
}

#[derive(Default)]
pub(crate) struct FrameStore {
    generation: u64,
    width: u32,
    height: u32,
    /// The latest frame's pixels, or empty once the host took them.
    bgra: Vec<u8>,
}

impl FrameStore {
    /// Stores a painted frame and returns its generation. `src` is CEF's full
    /// `width * height * 4` byte frame.
    pub(crate) fn paint(&mut self, src: &[u8], width: u32, height: u32) -> u64 {
        if self.bgra.len() == src.len() {
            self.bgra.copy_from_slice(src);
        } else {
            // `clear` keeps the capacity, so a buffer of a new size reallocates only to grow.
            self.bgra.clear();
            self.bgra.extend_from_slice(src);
        }
        self.width = width;
        self.height = height;
        self.generation = self.generation.saturating_add(1);
        self.generation
    }

    /// Moves the latest frame out when it is newer than `last_generation`, without copying it.
    /// Until the next paint, [`Self::copy_if_newer`] has no pixels to return.
    pub(crate) fn take_if_newer(&mut self, last_generation: u64) -> Option<FrameSnapshot> {
        if !self.has_pixels_newer_than(last_generation) {
            return None;
        }
        Some(FrameSnapshot {
            generation: self.generation,
            width: self.width,
            height: self.height,
            bgra: std::mem::take(&mut self.bgra),
        })
    }

    /// Copies the latest frame when it is newer than `last_generation` and still stored.
    pub(crate) fn copy_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        if !self.has_pixels_newer_than(last_generation) {
            return None;
        }
        Some(FrameSnapshot {
            generation: self.generation,
            width: self.width,
            height: self.height,
            bgra: self.bgra.clone(),
        })
    }

    fn has_pixels_newer_than(&self, last_generation: u64) -> bool {
        self.generation > last_generation
            && self.width > 0
            && self.height > 0
            && !self.bgra.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `width x height` frame whose every pixel is `[fill; 4]`.
    fn frame(width: u32, height: u32, fill: u8) -> Vec<u8> {
        vec![fill; width as usize * height as usize * 4]
    }

    fn pixel(bgra: &[u8], width: u32, x: u32, y: u32) -> u8 {
        bgra[(y * width + x) as usize * 4]
    }

    #[test]
    fn frame_rate_follows_the_display_up_to_120() {
        let hz = |rate: f64| Some(Duration::from_secs_f64(1.0 / rate));
        assert_eq!(frame_rate_for_refresh_interval(hz(120.0)), 120);
        assert_eq!(frame_rate_for_refresh_interval(hz(60.0)), 60);
        assert_eq!(frame_rate_for_refresh_interval(hz(59.94)), 60);
        assert_eq!(frame_rate_for_refresh_interval(hz(100.0)), 100);
        assert_eq!(frame_rate_for_refresh_interval(hz(240.0)), 120);
        assert_eq!(frame_rate_for_refresh_interval(hz(30.0)), 60);
        assert_eq!(frame_rate_for_refresh_interval(None), 60);
        assert_eq!(frame_rate_for_refresh_interval(Some(Duration::ZERO)), 60);
    }

    /// A frame whose left half is `left` and right half is `right`.
    fn halves(width: u32, height: u32, left: u8, right: u8) -> Vec<u8> {
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..height {
            for x in 0..width {
                let fill = if x < width / 2 { left } else { right };
                bgra.extend_from_slice(&[fill; 4]);
            }
        }
        bgra
    }

    #[test]
    fn first_paint_copies_the_whole_frame() {
        let mut store = FrameStore::default();
        assert_eq!(store.paint(&frame(4, 3, 7), 4, 3), 1);
        let snapshot = store.copy_if_newer(0).expect("frame");
        assert_eq!((snapshot.width, snapshot.height), (4, 3));
        assert!(snapshot.bgra.iter().all(|b| *b == 7));
    }

    #[test]
    fn a_dropped_capture_leaves_no_stale_pixels() {
        let mut store = FrameStore::default();
        store.paint(&halves(4, 2, 1, 1), 4, 2);
        // Chromium changed the left half in a capture it dropped before `on_paint`, then the
        // right half in the next one, whose dirty rectangle covers only the right half.
        store.paint(&halves(4, 2, 2, 3), 4, 2);
        let snapshot = store.copy_if_newer(1).expect("frame");
        for y in 0..2 {
            for x in 0..4 {
                let want = if x < 2 { 2 } else { 3 };
                assert_eq!(pixel(&snapshot.bgra, 4, x, y), want, "pixel ({x}, {y})");
            }
        }
    }

    #[test]
    fn an_untaken_buffer_is_reused_without_reallocating() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3);
        let stored = store.bgra.as_ptr();
        store.paint(&frame(4, 3, 9), 4, 3);
        assert_eq!(store.bgra.as_ptr(), stored, "same allocation");
        assert!(store.bgra.iter().all(|b| *b == 9));
    }

    #[test]
    fn a_new_size_replaces_the_whole_frame() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3);
        store.paint(&frame(5, 3, 2), 5, 3);
        let snapshot = store.copy_if_newer(0).expect("frame");
        assert_eq!((snapshot.width, snapshot.height), (5, 3));
        assert_eq!(snapshot.bgra.len(), 5 * 3 * 4);
        assert!(snapshot.bgra.iter().all(|b| *b == 2));
    }

    #[test]
    fn taking_moves_the_frame_out_without_a_copy() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 5), 4, 3);
        let stored = store.bgra.as_ptr();
        let taken = store.take_if_newer(0).expect("frame");
        assert_eq!(
            taken.bgra.as_ptr(),
            stored,
            "the host gets the stored buffer itself"
        );
        assert_eq!(taken.generation, 1);
        assert!(store.take_if_newer(0).is_none(), "nothing left to take");
        assert!(
            store.copy_if_newer(0).is_none(),
            "no pixels until the next paint"
        );
    }

    #[test]
    fn a_paint_after_a_take_stores_the_whole_frame() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3);
        store.take_if_newer(0);
        assert_eq!(store.paint(&frame(4, 3, 6), 4, 3), 2);
        let snapshot = store.take_if_newer(1).expect("frame");
        assert!(snapshot.bgra.iter().all(|b| *b == 6));
    }

    #[test]
    fn only_newer_frames_are_returned() {
        let mut store = FrameStore::default();
        assert!(store.copy_if_newer(0).is_none());
        store.paint(&frame(2, 2, 1), 2, 2);
        assert!(store.copy_if_newer(1).is_none());
        assert!(store.take_if_newer(1).is_none());
        assert_eq!(store.copy_if_newer(0).map(|f| f.generation), Some(1));
    }
}
