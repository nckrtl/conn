//! The turning sidebar badges: Working and a goal a run is checking turn their
//! `circle-dashed-dot` once every [`TURN_SECONDS`].
//!
//! The rows stay still. A turning badge's slot records where it was painted, and a sibling view
//! of the cached sidebar, [`BadgeMotion`], draws its glyph there, rotated by the GPU: the glyph is
//! rasterised once into the sprite atlas, and each tick only moves its transform. A tick
//! notifies only this view, so the sidebar and the header keep their cached frames.
//!
//! One timer serves every badge, on a fixed grid of [`FRAMES_PER_SECOND`]. It runs only while a
//! turning badge is painted, the window is active and on screen, and the system does not ask for
//! reduced motion; otherwise the badges stand still where they were and nothing ticks.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{
    App, AppContext as _, Bounds, ContentMask, Context, Hsla, IntoElement, Pixels, Radians, Render,
    SharedString, Styled as _, Subscription, TransformationMatrix, WeakEntity, Window, canvas, px,
};

/// One full turn of a badge, in seconds (`working-turn 8s linear infinite` in the lab).
pub(crate) const TURN_SECONDS: f32 = 8.0;
/// Ticks a second while a badge turns. At 8 s a turn the glyph moves 11.25° a tick, under a
/// pixel at a 10px badge's rim, so it reads as a slow, steady turn.
pub(crate) const FRAMES_PER_SECOND: u32 = 4;
/// Time between ticks.
const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / FRAMES_PER_SECOND as u64);
/// The side of a badge glyph.
pub(crate) const GLYPH_PX: f32 = 10.0;

/// A turning badge as the sidebar painted it.
#[derive(Clone)]
struct Slot {
    bounds: Bounds<Pixels>,
    clip: ContentMask<Pixels>,
    glyph: SharedString,
    color: Hsla,
}

/// Where the sidebar painted its turning badges. The sidebar clears it when it renders and its
/// slots fill it as they paint; a frame that reuses the cached sidebar keeps the last ones.
#[derive(Clone, Default)]
pub(crate) struct TurningBadges(Rc<RefCell<Vec<Slot>>>);

impl TurningBadges {
    /// Starts a sidebar render: the slots it paints replace the old ones.
    pub(crate) fn begin(&self) {
        self.0.borrow_mut().clear();
    }

    /// The place of a turning badge: it paints nothing itself.
    pub(crate) fn slot(&self, glyph: &'static str, color: Hsla) -> impl IntoElement + use<> {
        let slots = self.clone();
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                let clip = window.content_mask();
                if clip.bounds.intersects(&bounds) {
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
        .size(px(GLYPH_PX))
    }
}

/// How far the badges have turned, in turns. It moves only while they turn, so a badge that
/// stops stands where it was and starts again from there.
#[derive(Clone, Copy, Debug, Default)]
struct Clock {
    turned: f32,
    since: Option<Instant>,
}

impl Clock {
    /// The turn at `now`, running or not as `run` says.
    fn at(&mut self, now: Instant, run: bool) -> f32 {
        let moved =
            |since: Instant| now.saturating_duration_since(since).as_secs_f32() / TURN_SECONDS;
        match (self.since, run) {
            (Some(since), true) => (self.turned + moved(since)).fract(),
            (Some(since), false) => {
                self.turned = (self.turned + moved(since)).fract();
                self.since = None;
                self.turned
            }
            (None, true) => {
                self.since = Some(now);
                self.turned
            }
            (None, false) => self.turned,
        }
    }
}

/// How long after `since_epoch` the next tick is due: the next point of a [`FRAME_INTERVAL`]
/// grid, so a late frame does not stretch the period.
fn next_tick_delay(since_epoch: Duration) -> Duration {
    let interval = FRAME_INTERVAL.as_nanos();
    let delay = interval - since_epoch.as_nanos() % interval;
    Duration::from_nanos(u64::try_from(delay).unwrap_or(u64::MAX))
}

/// Whether badges may turn in `window` now.
fn may_turn(window: &Window, cx: &App) -> bool {
    window.is_window_active() && window.is_visible() && !cx.reduce_motion()
}

/// The view that draws the turning badges over the cached sidebar; see the module docs.
pub(crate) struct BadgeMotion {
    badges: TurningBadges,
    clock: Rc<Cell<Clock>>,
    /// A tick is due.
    pending: Rc<Cell<bool>>,
    epoch: Option<Instant>,
    _activation: Subscription,
    _visibility: Subscription,
}

impl BadgeMotion {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        Self {
            badges: TurningBadges::default(),
            clock: Rc::default(),
            pending: Rc::default(),
            epoch: None,
            // macOS posts no change of its reduced-motion switch, so read it again each time the
            // window comes forward. Activation redraws the window, which starts or stops the
            // badges.
            _activation: cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active() {
                    gpui_kit::base::apply_system_reduce_motion(cx);
                }
                cx.notify();
            }),
            _visibility: cx.observe_window_visibility(window, |_, _, _, cx| cx.notify()),
        }
    }

    /// Where the sidebar records its turning badges.
    pub(crate) fn badges(&self) -> &TurningBadges {
        &self.badges
    }

    /// Asks for one tick on the next grid point, unless one is due.
    fn schedule(
        this: &WeakEntity<Self>,
        pending: &Rc<Cell<bool>>,
        epoch: Instant,
        window: &Window,
        cx: &mut App,
    ) {
        if pending.replace(true) {
            return;
        }
        let delay = next_tick_delay(
            cx.background_executor()
                .now()
                .saturating_duration_since(epoch),
        );
        let (this, pending, handle) = (this.clone(), Rc::clone(pending), window.window_handle());
        cx.spawn(async move |cx| {
            cx.background_executor().timer(delay).await;
            pending.set(false);
            let _ = cx.update_window(handle, |_, window, cx| {
                // A window that went to the back since stays still.
                if may_turn(window, cx) {
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
            });
        })
        .detach();
    }
}

impl Render for BadgeMotion {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let badges = self.badges.clone();
        let clock = Rc::clone(&self.clock);
        let pending = Rc::clone(&self.pending);
        let epoch = *self
            .epoch
            .get_or_insert_with(|| cx.background_executor().now());
        let this = cx.weak_entity();
        canvas(
            |_, _, _| {},
            move |_, (), window, cx| {
                let slots = badges.0.borrow();
                let run = !slots.is_empty() && may_turn(window, cx);
                let mut state = clock.get();
                let turned = state.at(cx.background_executor().now(), run);
                clock.set(state);
                let scale = window.scale_factor();
                let angle = Radians(turned * std::f32::consts::TAU);
                for slot in slots.iter() {
                    let center = slot.bounds.center();
                    let transform = TransformationMatrix::unit()
                        .translate(center.scale(scale))
                        .rotate(angle)
                        .translate(center.scale(-scale));
                    window.with_content_mask(Some(slot.clip), |window| {
                        if let Err(error) = window.paint_svg(
                            slot.bounds,
                            slot.glyph.clone(),
                            None,
                            transform,
                            slot.color,
                            cx,
                        ) {
                            log::debug!("turning badge paint failed: {error}");
                        }
                    });
                }
                drop(slots);
                if run {
                    Self::schedule(&this, &pending, epoch, window, cx);
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_turns_only_while_running_and_resumes_where_it_stopped() {
        let start = Instant::now();
        let at = |s: f32| start + Duration::from_secs_f32(s);
        let mut clock = Clock::default();
        assert_eq!(clock.at(at(0.0), true), 0.0);
        assert!(
            (clock.at(at(2.0), true) - 0.25).abs() < 1e-4,
            "a quarter turn in 2 s"
        );
        // Stopped: it stands still however long it waits.
        assert!((clock.at(at(4.0), false) - 0.5).abs() < 1e-4);
        assert!((clock.at(at(60.0), false) - 0.5).abs() < 1e-4);
        // Running again: it carries on from where it stopped.
        assert!((clock.at(at(60.0), true) - 0.5).abs() < 1e-4);
        assert!((clock.at(at(62.0), true) - 0.75).abs() < 1e-4);
        assert!((clock.at(at(66.0), true) - 0.25).abs() < 1e-4, "it wraps");
    }

    #[test]
    fn ticks_fall_on_the_frame_grid() {
        assert_eq!(next_tick_delay(Duration::ZERO), FRAME_INTERVAL);
        assert_eq!(
            next_tick_delay(FRAME_INTERVAL / 4),
            FRAME_INTERVAL - FRAME_INTERVAL / 4
        );
        assert_eq!(next_tick_delay(FRAME_INTERVAL * 7), FRAME_INTERVAL);
    }
}
