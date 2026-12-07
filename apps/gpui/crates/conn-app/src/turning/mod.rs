//! Turning glyphs: a sidebar badge while its thread works (and, in the chat, a goal's
//! "Checking" glyph). Each turns once every [`TURN_SECONDS`].
//!
//! The render server turns them, not GPUI: each turning glyph is a Core Animation layer inside
//! GPUI's `CAMetalLayer` ([`layers`]), spun by a `transform.rotation.z` animation, so a turning
//! glyph costs the app no frame at all.
//!
//! # Using it
//!
//! - A region that shows turning glyphs owns a [`TurningSlots`] (from [`TurningHost::slots`]).
//!   It calls [`TurningSlots::begin`] each time it renders, and draws
//!   [`TurningSlots::slot`] where a glyph goes: the slot keeps the place and records where it
//!   was painted. A cached region's slots stand while its frame is reused.
//! - One [`TurningHost`] per window draws every region's slots. It is mounted after every
//!   region and before the root's overlays.
//! - The app calls [`TurningHost::set_covered`] with whether a root overlay (menu, modal,
//!   palette) is open. Deferred overlays and tooltips say where they reach themselves
//!   (`conn_ui::overlay`), and cover the glyphs only there; a drag ghost covers through
//!   `App::has_active_drag`, and a cached region hands the host its `Covers`
//!   ([`TurningHost::watch`]).
//!
//! # Who draws a glyph
//!
//! A Core Animation layer and GPUI's Metal frame do not reach the screen in the same composite:
//! a layer move can show one composite before the frame that moved it. So Core Animation draws
//! a glyph only while it stands still. While glyphs move (a scroll, a resize, a reflow), GPUI
//! paints them still at the current turn in the same frame as their rows, and hands back once
//! nothing has moved for [`SETTLE`], with one frame of overlap each way ([`next_mode`]). A new
//! glyph starts out GPUI-drawn. Layers also sit above every GPUI pixel, so while an overlay is
//! drawn they hide and GPUI paints the glyphs under it.
//!
//! The turn stops (Core Animation's root `speed` 0, at the current phase) while the window is
//! at the back or hidden, or the system asks for reduced motion; macOS posts no change of that
//! switch, so it is read again whenever the window comes forward.

#[cfg(target_os = "macos")]
pub(crate) mod layers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use conn_ui::overlay::Covers;
use gpui_kit::{
    App, Bounds, ContentMask, Context, Hsla, IntoElement, Pixels, Radians, Render, SharedString,
    Styled as _, Subscription, TransformationMatrix, WeakEntity, Window, canvas,
};

/// One full turn, in seconds (`working-turn 8s linear infinite` in the lab).
pub(crate) const TURN_SECONDS: f32 = 8.0;

/// How long glyphs must stand still before Core Animation draws them again.
pub(crate) const SETTLE: Duration = Duration::from_millis(50);

/// A turning glyph as its region painted it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Slot {
    /// Where the glyph goes, in window points.
    pub(crate) bounds: Bounds<Pixels>,
    /// The content mask it was painted under.
    pub(crate) clip: Bounds<Pixels>,
    pub(crate) glyph: SharedString,
    pub(crate) color: Hsla,
}

/// One region's turning glyphs, as it last painted them; see the module docs.
#[derive(Clone, Default)]
pub(crate) struct TurningSlots(Rc<RefCell<Vec<Slot>>>);

impl TurningSlots {
    /// Starts the region's render: the slots it paints now replace the old ones.
    pub(crate) fn begin(&self) {
        self.0.borrow_mut().clear();
    }

    /// The place of a turning glyph `size` square: it paints nothing itself.
    pub(crate) fn slot(
        &self,
        glyph: &'static str,
        color: Hsla,
        size: Pixels,
    ) -> impl IntoElement + use<> {
        let slots = self.clone();
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                let ContentMask { bounds: clip } = window.content_mask();
                #[cfg(feature = "badge-bench")]
                crate::badge_bench::paint_reference(bounds, window);
                if clip.intersects(&bounds) {
                    slots.0.borrow_mut().push(Slot {
                        bounds,
                        clip,
                        glyph: glyph.into(),
                        color,
                    });
                }
            },
        )
        .flex_none()
        .size(size)
    }
}

/// Who draws the glyphs this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Core Animation turns them; GPUI paints none.
    #[default]
    Still,
    /// GPUI paints them. `first` is the first moving frame: the layers still show, moved to the
    /// new places, under GPUI's glyphs, and hide on the next frame.
    Moving { first: bool },
    /// The last frame GPUI paints, over the layers shown again.
    Handoff,
}

/// The next frame's [`Mode`]: `changed` when a glyph moved, appeared or went (or the window
/// resized) since the last frame, `settled` once nothing has changed for [`SETTLE`], `empty`
/// when no glyph is left.
#[must_use]
pub(crate) fn next_mode(mode: Mode, changed: bool, settled: bool, empty: bool) -> Mode {
    match (mode, changed) {
        (Mode::Still, true) if !empty => Mode::Moving { first: true },
        (Mode::Still, _) => Mode::Still,
        (Mode::Moving { .. } | Mode::Handoff, true) => Mode::Moving { first: false },
        (Mode::Moving { .. }, false) if settled => Mode::Handoff,
        (Mode::Moving { .. }, false) => Mode::Moving { first: false },
        (Mode::Handoff, false) => Mode::Still,
    }
}

/// How far the glyphs have turned, in turns, on a clock in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Phase {
    /// The turn when it last stopped or started.
    pub(crate) turns: f64,
    /// When it started running, or `None` while stopped.
    pub(crate) since: Option<f64>,
}

impl Phase {
    /// The turn at `now`.
    #[must_use]
    pub(crate) fn at(self, now: f64) -> f64 {
        match self.since {
            Some(since) => (self.turns + (now - since).max(0.0) / f64::from(TURN_SECONDS)).fract(),
            None => self.turns,
        }
    }

    /// Starts or stops the turn at `now`, keeping its phase.
    #[must_use]
    pub(crate) fn run(self, run: bool, now: f64) -> Self {
        if run == self.since.is_some() {
            return self;
        }
        Self {
            turns: self.at(now),
            since: run.then_some(now),
        }
    }
}

/// `origin` (a point inside a clip whose window origin is `clip`) moved so its window position
/// falls on a device pixel at `scale`, as GPUI places a sprite.
#[must_use]
pub(crate) fn snap(origin: (f64, f64), clip: (f64, f64), scale: f64) -> (f64, f64) {
    let on_pixels = |v: f64, at: f64| ((at + v) * scale).round() / scale - at;
    (on_pixels(origin.0, clip.0), on_pixels(origin.1, clip.1))
}

/// What draws the layers: Core Animation in a real macOS window, a recorder in tests, nothing
/// where there are no layers (a headless window off the tests).
pub(crate) trait Layers {
    /// Puts a layer on each of `slots` and hides the rest. With `reveal` false a hidden layer
    /// stays hidden this frame.
    fn sync(&mut self, slots: &[Slot], scale: f32, reveal: bool, cx: &App);
    /// Hides or shows every layer.
    fn set_hidden(&mut self, hidden: bool);
    /// Starts or stops the turn at the current phase.
    fn set_running(&mut self, run: bool);
    /// The current turn, for a still glyph GPUI paints in a layer's place.
    fn turns(&self) -> f64;
    /// The root layer's timing, `(speed, timeOffset, shown turn)`, where there is one.
    #[cfg(feature = "badge-bench")]
    fn root_timing(&self) -> Option<(f32, f64, f64)> {
        None
    }
}

/// What the host's motion state carries between frames.
#[derive(Default)]
struct Motion {
    mode: Mode,
    last: Vec<Slot>,
    viewport: Option<gpui_kit::Size<Pixels>>,
    changed_at: Option<Instant>,
}

/// Whether glyphs may turn in `window` now.
fn may_turn(window: &Window, cx: &App) -> bool {
    window.is_window_active() && window.is_visible() && !cx.reduce_motion()
}

/// Paints each slot's glyph still, turned `turns` of a full turn.
fn paint_still(slots: &[Slot], turns: f64, window: &mut Window, cx: &mut App) {
    let scale = window.scale_factor();
    #[expect(clippy::cast_possible_truncation, reason = "a turn fits an f32")]
    let angle = Radians(turns as f32 * std::f32::consts::TAU);
    for slot in slots {
        let center = slot.bounds.center();
        let transform = TransformationMatrix::unit()
            .translate(center.scale(scale))
            .rotate(angle)
            .translate(center.scale(-scale));
        window.with_content_mask(Some(ContentMask { bounds: slot.clip }), |window| {
            if let Err(error) = window.paint_svg(
                slot.bounds,
                slot.glyph.clone(),
                None,
                transform,
                slot.color,
                cx,
            ) {
                log::debug!("turning glyph paint failed: {error}");
            }
        });
    }
}

type SharedLayers = Rc<RefCell<Option<Box<dyn Layers>>>>;

/// The window's turning glyphs; see the module docs.
pub(crate) struct TurningHost {
    regions: Vec<TurningSlots>,
    /// Cached regions' overlays.
    watched: Vec<Covers>,
    /// A root overlay is open (the app's [`Self::set_covered`]).
    covered: Rc<Cell<bool>>,
    layers: SharedLayers,
    attach_tried: Rc<Cell<bool>>,
    motion: Rc<RefCell<Motion>>,
    /// Whether GPUI painted the glyphs in the last frame, for tests.
    #[cfg(test)]
    gpui_painted: Rc<Cell<bool>>,
    /// Where the unscoped overlays of the last frame drawn reach, for tests.
    #[cfg(test)]
    last_overlays: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    _activation: Subscription,
    _visibility: Subscription,
}

impl TurningHost {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        Self {
            regions: Vec::new(),
            watched: Vec::new(),
            covered: Rc::default(),
            layers: Rc::default(),
            attach_tried: Rc::default(),
            motion: Rc::default(),
            #[cfg(test)]
            gpui_painted: Rc::default(),
            #[cfg(test)]
            last_overlays: Rc::default(),
            _activation: cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    gpui_kit::base::apply_system_reduce_motion(cx);
                } else {
                    this.stop_now(window, cx);
                }
                cx.notify();
            }),
            _visibility: cx.observe_window_visibility(window, |this, _, window, cx| {
                if !window.is_visible() {
                    this.stop_now(window, cx);
                }
                cx.notify();
            }),
        }
    }

    /// A new region's slots, drawn by this host.
    pub(crate) fn slots(&mut self) -> TurningSlots {
        let slots = TurningSlots::default();
        self.regions.push(slots.clone());
        slots
    }

    /// Counts the overlays a cached region draws as covering the glyphs.
    pub(crate) fn watch(&mut self, covers: Covers) {
        self.watched.push(covers);
    }

    /// Whether a root overlay the app draws (menu, modal, palette) is open this frame.
    pub(crate) fn set_covered(&self, covered: bool) {
        self.covered.set(covered);
    }

    /// The Core Animation root's timing, `(speed, timeOffset, shown turn)`, for the bench.
    #[cfg(feature = "badge-bench")]
    pub(crate) fn root_timing(&self) -> Option<(f32, f64, f64)> {
        self.layers
            .borrow()
            .as_ref()
            .and_then(|layers| layers.root_timing())
    }

    /// Uses `layers` instead of Core Animation's (tests).
    #[cfg(test)]
    pub(crate) fn set_layers_for_test(&mut self, layers: Box<dyn Layers>) {
        *self.layers.borrow_mut() = Some(layers);
        self.attach_tried.set(true);
    }

    /// Where the unscoped overlays of the last frame drawn reach.
    #[cfg(test)]
    pub(crate) fn last_overlays_for_test(&self) -> Vec<Bounds<Pixels>> {
        self.last_overlays.borrow().clone()
    }

    /// Whether GPUI painted the glyphs in the last frame drawn.
    #[cfg(test)]
    pub(crate) fn gpui_painted_for_test(&self) -> bool {
        self.gpui_painted.get()
    }

    /// Stops the turn without waiting for a frame: a hidden window may draw none.
    fn stop_now(&self, window: &Window, cx: &App) {
        if !may_turn(window, cx)
            && let Some(layers) = self.layers.borrow_mut().as_mut()
        {
            layers.set_running(false);
        }
    }
}

impl Render for TurningHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let regions = self.regions.clone();
        let watched = self.watched.clone();
        let covered = Rc::clone(&self.covered);
        let layers = Rc::clone(&self.layers);
        let attach_tried = Rc::clone(&self.attach_tried);
        let motion = Rc::clone(&self.motion);
        #[cfg(test)]
        let gpui_painted = Rc::clone(&self.gpui_painted);
        #[cfg(test)]
        let last_overlays = Rc::clone(&self.last_overlays);
        let this = cx.weak_entity();
        canvas(
            |_, _, _| {},
            move |_, (), window, cx| {
                let slots: Vec<Slot> = regions
                    .iter()
                    .flat_map(|region| region.0.borrow().clone())
                    .collect();
                // An overlay covers the glyphs only where it reaches one of them: the turn list
                // in the chat leaves the sidebar's badges turning.
                let overlays = conn_ui::overlay::take_frame(window.window_handle().window_id());
                #[cfg(test)]
                last_overlays.replace(overlays.clone());
                let covered = covered.get()
                    || cx.has_active_drag()
                    || slots.iter().any(|slot| {
                        overlays.iter().any(|reach| reach.intersects(&slot.bounds))
                            || watched.iter().any(|covers| covers.reaches(&slot.bounds))
                    });
                let run = !slots.is_empty() && may_turn(window, cx);
                let mut layers = layers.borrow_mut();
                if layers.is_none() && !attach_tried.replace(true) {
                    #[cfg(target_os = "macos")]
                    {
                        *layers = layers::CaLayers::attach(window)
                            .map(|layers| Box::new(layers) as Box<dyn Layers>);
                    }
                }
                let Some(layers) = layers.as_mut() else {
                    // No layers: GPUI paints every glyph, still.
                    #[cfg(test)]
                    gpui_painted.set(!slots.is_empty());
                    paint_still(&slots, 0.0, window, cx);
                    return;
                };
                let now = cx.background_executor().now();
                let mut motion = motion.borrow_mut();
                let viewport = window.viewport_size();
                let changed = motion.last != slots || motion.viewport != Some(viewport);
                if changed {
                    motion.changed_at = Some(now);
                    motion.last.clone_from(&slots);
                    motion.viewport = Some(viewport);
                }
                let settled = motion
                    .changed_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= SETTLE);
                let next = next_mode(motion.mode, changed, settled, slots.is_empty());
                motion.mode = next;
                drop(motion);
                let gpui_paints = covered || next != Mode::Still;
                layers.sync(
                    &slots,
                    window.scale_factor(),
                    next != (Mode::Moving { first: true }),
                    cx,
                );
                layers.set_running(run && !covered);
                layers.set_hidden(covered || next == (Mode::Moving { first: false }));
                // Ask for the frame that ends the handoff.
                match next {
                    Mode::Moving { .. } if changed => settle_later(&this, cx),
                    Mode::Handoff => {
                        let this = this.clone();
                        window.on_next_frame(move |_, cx| {
                            let _ = this.update(cx, |_, cx| cx.notify());
                        });
                    }
                    _ => {}
                }
                #[cfg(test)]
                gpui_painted.set(gpui_paints && !slots.is_empty());
                if gpui_paints {
                    let turns = layers.turns();
                    paint_still(&slots, turns, window, cx);
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

/// Draws the host again once glyphs that just moved have stood still for [`SETTLE`].
fn settle_later(this: &WeakEntity<TurningHost>, cx: &mut App) {
    let this = this.clone();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(SETTLE).await;
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

#[cfg(test)]
pub(crate) mod testing {
    //! A [`Layers`] that records what it was told, for headless tests.

    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::App;

    use super::{Layers, Phase, Slot};

    /// What the recorder last saw.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Recorded {
        pub(crate) slots: Vec<Slot>,
        pub(crate) hidden: bool,
        pub(crate) running: bool,
        pub(crate) syncs: usize,
    }

    /// Records into a shared [`Recorded`].
    pub(crate) struct Recorder(pub(crate) Rc<RefCell<Recorded>>);

    impl Layers for Recorder {
        fn sync(&mut self, slots: &[Slot], _: f32, _: bool, _: &App) {
            let mut seen = self.0.borrow_mut();
            seen.slots = slots.to_vec();
            seen.syncs += 1;
        }

        fn set_hidden(&mut self, hidden: bool) {
            self.0.borrow_mut().hidden = hidden;
        }

        fn set_running(&mut self, run: bool) {
            self.0.borrow_mut().running = run;
        }

        fn turns(&self) -> f64 {
            Phase::default().turns
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_hands_the_glyphs_to_gpui_and_back_with_one_overlap_frame_each_way() {
        // Still: a move starts the handoff; the layers show under GPUI's glyphs this frame.
        let first = next_mode(Mode::Still, true, false, false);
        assert_eq!(first, Mode::Moving { first: true });
        // More moves: GPUI alone.
        let moving = next_mode(first, true, false, false);
        assert_eq!(moving, Mode::Moving { first: false });
        // Standing, not yet settled: still GPUI.
        assert_eq!(next_mode(moving, false, false, false), moving);
        assert_eq!(
            next_mode(first, false, false, false),
            Mode::Moving { first: false }
        );
        // Settled: one frame of both, then Core Animation alone.
        let handoff = next_mode(moving, false, true, false);
        assert_eq!(handoff, Mode::Handoff);
        assert_eq!(next_mode(handoff, false, true, false), Mode::Still);
        // A move during the handoff goes back to GPUI.
        assert_eq!(
            next_mode(handoff, true, false, false),
            Mode::Moving { first: false }
        );
    }

    #[test]
    fn the_last_glyph_going_needs_no_handoff() {
        assert_eq!(next_mode(Mode::Still, true, false, true), Mode::Still);
        assert_eq!(next_mode(Mode::Still, false, true, false), Mode::Still);
    }

    #[test]
    fn the_phase_turns_once_every_eight_seconds_and_keeps_its_place_while_stopped() {
        let phase = Phase::default().run(true, 10.0);
        assert!(
            (phase.at(12.0) - 0.25).abs() < 1e-9,
            "a quarter turn in 2 s"
        );
        assert!((phase.at(18.0)).abs() < 1e-9, "a full turn in 8 s");
        assert!((phase.at(19.0) - 0.125).abs() < 1e-9, "it wraps");
        let stopped = phase.run(false, 14.0);
        assert!((stopped.turns - 0.5).abs() < 1e-9);
        assert!((stopped.at(100.0) - 0.5).abs() < 1e-9, "stopped, it stands");
        let again = stopped.run(true, 100.0);
        assert!(
            (again.at(102.0) - 0.75).abs() < 1e-9,
            "it carries on from where it stopped"
        );
        assert_eq!(again.run(true, 103.0), again, "running already");
        assert!(
            (phase.at(9.0)).abs() < 1e-9,
            "a clock read early is no turn back"
        );
    }

    #[test]
    fn a_glyph_origin_snaps_to_device_pixels_in_window_space() {
        // At 2x: 10.3 pt inside a clip at 4.1 pt lands at 14.5 pt in the window.
        let (x, y) = snap((10.3, 0.2), (4.1, 0.0), 2.0);
        assert!((x + 4.1 - 14.5).abs() < 1e-9, "x {x}");
        assert!((y - 0.0).abs() < 1e-9, "y {y}");
        // At 1x: whole points.
        let (x, y) = snap((3.4, 7.6), (0.5, 0.5), 1.0);
        assert!((x + 0.5 - 4.0).abs() < 1e-9, "x {x}");
        assert!((y + 0.5 - 8.0).abs() < 1e-9, "y {y}");
        // On a pixel already: unchanged.
        assert_eq!(snap((2.5, 3.0), (1.0, 1.0), 2.0), (2.5, 3.0));
    }
}
