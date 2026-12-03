//! The latest offscreen frame CEF painted, kept with as few full-frame copies as the host allows.
//!
//! CEF hands `on_paint` a full BGRA frame plus the rectangles that changed since the last paint.
//! [`FrameStore`] keeps one persistent buffer: while it still holds the previous frame, a paint
//! copies only the changed rows of each dirty rectangle into it, with no allocation. The host
//! takes the buffer with [`FrameStore::take_if_newer`], which moves it out without a copy; the
//! next paint then rebuilds the buffer from CEF's full frame.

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

/// A changed rectangle of a paint, in frame pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirtyRect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// How a paint reached the stored buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaintCopy {
    /// The whole frame: the first paint, a new size, no dirty rectangles, or a buffer the host
    /// took.
    Full,
    /// Only the dirty rectangles, this many bytes.
    Dirty(usize),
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
    /// Stores a painted frame. `src` is CEF's full `width * height * 4` byte frame.
    pub(crate) fn paint(
        &mut self,
        src: &[u8],
        width: u32,
        height: u32,
        dirty: &[DirtyRect],
    ) -> (u64, PaintCopy) {
        let holds_previous = self.width == width
            && self.height == height
            && !self.bgra.is_empty()
            && self.bgra.len() == src.len();
        let copy = if holds_previous && !dirty.is_empty() {
            PaintCopy::Dirty(copy_dirty_rects(&mut self.bgra, src, width, height, dirty))
        } else {
            // `clear` keeps the capacity, so an untaken buffer of the right size never reallocates.
            self.bgra.clear();
            self.bgra.extend_from_slice(src);
            PaintCopy::Full
        };
        self.width = width;
        self.height = height;
        self.generation = self.generation.saturating_add(1);
        (self.generation, copy)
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

/// Copies each dirty rectangle, clamped to the frame, from `src` into `dst` row by row and
/// returns the bytes copied. Both buffers are `width * height * 4` bytes.
fn copy_dirty_rects(
    dst: &mut [u8],
    src: &[u8],
    width: u32,
    height: u32,
    dirty: &[DirtyRect],
) -> usize {
    let stride = width as usize * 4;
    let mut copied = 0;
    for rect in dirty {
        let x0 = rect.x.clamp(0, width as i32) as usize;
        let y0 = rect.y.clamp(0, height as i32) as usize;
        let x1 = rect.x.saturating_add(rect.width).clamp(0, width as i32) as usize;
        let y1 = rect.y.saturating_add(rect.height).clamp(0, height as i32) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (start, end) = (x0 * 4, x1 * 4);
        for row in y0..y1 {
            let offset = row * stride;
            dst[offset + start..offset + end].copy_from_slice(&src[offset + start..offset + end]);
        }
        copied += (end - start) * (y1 - y0);
    }
    copied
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

    #[test]
    fn first_paint_copies_the_whole_frame() {
        let mut store = FrameStore::default();
        let (generation, copy) = store.paint(&frame(4, 3, 7), 4, 3, &[]);
        assert_eq!((generation, copy), (1, PaintCopy::Full));
        let snapshot = store.copy_if_newer(0).expect("frame");
        assert_eq!((snapshot.width, snapshot.height), (4, 3));
        assert!(snapshot.bgra.iter().all(|b| *b == 7));
    }

    #[test]
    fn a_dirty_paint_copies_only_its_rectangles() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3, &[]);
        let dirty = [DirtyRect {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        }];
        // CEF's buffer is the full new frame; only the dirty part may reach the store.
        let (generation, copy) = store.paint(&frame(4, 3, 9), 4, 3, &dirty);
        assert_eq!((generation, copy), (2, PaintCopy::Dirty(2 * 4)));
        let snapshot = store.copy_if_newer(1).expect("frame");
        for y in 0..3 {
            for x in 0..4 {
                let inside = y == 1 && (1..3).contains(&x);
                assert_eq!(pixel(&snapshot.bgra, 4, x, y), if inside { 9 } else { 1 });
            }
        }
    }

    #[test]
    fn dirty_rectangles_are_clamped_to_the_frame() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3, &[]);
        let dirty = [
            DirtyRect {
                x: -2,
                y: 2,
                width: 100,
                height: 100,
            },
            DirtyRect {
                x: 10,
                y: 10,
                width: 5,
                height: 5,
            },
        ];
        let (_, copy) = store.paint(&frame(4, 3, 9), 4, 3, &dirty);
        assert_eq!(copy, PaintCopy::Dirty(4 * 4));
        let snapshot = store.copy_if_newer(0).expect("frame");
        assert_eq!(pixel(&snapshot.bgra, 4, 3, 2), 9);
        assert_eq!(pixel(&snapshot.bgra, 4, 3, 1), 1);
    }

    #[test]
    fn a_new_size_copies_the_whole_frame() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3, &[]);
        let dirty = [DirtyRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }];
        let (_, copy) = store.paint(&frame(5, 3, 2), 5, 3, &dirty);
        assert_eq!(copy, PaintCopy::Full);
        let snapshot = store.copy_if_newer(0).expect("frame");
        assert_eq!(snapshot.bgra.len(), 5 * 3 * 4);
        assert!(snapshot.bgra.iter().all(|b| *b == 2));
    }

    #[test]
    fn taking_moves_the_frame_out_without_a_copy() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 5), 4, 3, &[]);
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
    fn a_paint_after_a_take_rebuilds_the_whole_frame() {
        let mut store = FrameStore::default();
        store.paint(&frame(4, 3, 1), 4, 3, &[]);
        store.take_if_newer(0);
        let dirty = [DirtyRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }];
        // The buffer left the store, so the dirty rectangle alone would leave the rest blank.
        let (generation, copy) = store.paint(&frame(4, 3, 6), 4, 3, &dirty);
        assert_eq!((generation, copy), (2, PaintCopy::Full));
        let snapshot = store.take_if_newer(1).expect("frame");
        assert!(snapshot.bgra.iter().all(|b| *b == 6));
    }

    #[test]
    fn only_newer_frames_are_returned() {
        let mut store = FrameStore::default();
        assert!(store.copy_if_newer(0).is_none());
        store.paint(&frame(2, 2, 1), 2, 2, &[]);
        assert!(store.copy_if_newer(1).is_none());
        assert!(store.take_if_newer(1).is_none());
        assert_eq!(store.copy_if_newer(0).map(|f| f.generation), Some(1));
    }
}
