//! Overlays: what GPUI draws over other content (menus, popovers, hover cards, pins, tooltips).
//!
//! Some content is not GPUI's: Conn's turning badges are Core Animation layers above every GPUI
//! pixel, so nothing GPUI draws can cover them. They hide while an overlay is drawn. GPUI
//! exposes no occlusion test, so every overlay says it is there by going through this module:
//!
//! - [`deferred`] instead of `gpui_kit::deferred` for menus, popovers, hover cards and pins;
//! - [`cover`] around any other overlay content (the tooltip view, a root modal);
//!
//! A drag ghost needs nothing: `App::has_active_drag` tells it. A test in `conn-app`
//! (`overlay_guard_tests.rs`) fails on any `deferred(`, `.tooltip(` or `defer_draw(` that
//! bypasses this module.
//!
//! An overlay registers where it can reach ([`reach`]) while it is drawn, so content it cannot
//! reach (the turn list in the chat does not reach the sidebar) is not covered. Content a cached
//! view draws registers in that view's own `Covers` ([`scoped`]), which keeps it while the
//! view's frame is reused; the rest registers in its window's frame list, which its reader takes
//! each frame ([`take_frame`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, Bounds, Deferred, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Window, WindowId,
};

/// Where the overlays of one cached view reach, kept while its frame is reused.
#[derive(Clone, Debug, Default)]
pub struct Covers(Rc<RefCell<Vec<Bounds<Pixels>>>>);

impl Covers {
    /// Starts the view's render: the overlays it draws now replace the old ones.
    pub fn begin(&self) {
        self.0.borrow_mut().clear();
    }

    /// Whether one of the view's overlays reaches `area`.
    #[must_use]
    pub fn reaches(&self, area: &Bounds<Pixels>) -> bool {
        self.0.borrow().iter().any(|reach| reach.intersects(area))
    }

    fn add(&self, reach: Bounds<Pixels>) {
        self.0.borrow_mut().push(reach);
    }
}

/// Where an overlay laid out at `bounds` may draw. An anchored overlay is placed after layout
/// and may shift by up to its own size to stay in the window, so its box widens by its size on
/// every side. One with no size can be anywhere.
#[must_use]
pub fn reach(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    let size = bounds.size;
    if size.width <= Pixels::ZERO || size.height <= Pixels::ZERO {
        return Bounds::new(
            gpui_kit::point(gpui_kit::px(-1.0e6), gpui_kit::px(-1.0e6)),
            gpui_kit::size(gpui_kit::px(2.0e6), gpui_kit::px(2.0e6)),
        );
    }
    Bounds::new(
        bounds.origin - gpui_kit::point(size.width, size.height),
        gpui_kit::size(size.width * 3.0, size.height * 3.0),
    )
}

thread_local! {
    /// The [`Covers`] of the cached views rendering now, innermost last.
    static SCOPE: RefCell<Vec<Covers>> = const { RefCell::new(Vec::new()) };
    /// Where the overlays drawn outside any scope reach, by window, since their reader last took
    /// them.
    static FRAME: RefCell<HashMap<WindowId, Vec<Bounds<Pixels>>>> = RefCell::new(HashMap::new());
}

/// Renders `f` for a cached view: the overlays its content builds count in `covers`.
pub fn scoped<R>(covers: &Covers, f: impl FnOnce() -> R) -> R {
    SCOPE.with(|scope| scope.borrow_mut().push(covers.clone()));
    let result = f();
    SCOPE.with(|scope| scope.borrow_mut().pop());
    result
}

/// Where the overlays `window` drew outside any scope since the last call reach, and starts
/// again. One reader takes them each frame, after every overlay has registered (in its paint).
#[must_use]
pub fn take_frame(window: WindowId) -> Vec<Bounds<Pixels>> {
    FRAME.with(|frame| frame.borrow_mut().remove(&window).unwrap_or_default())
}

/// `gpui_kit::deferred` for an overlay: drawn above the rest, and counted.
pub fn deferred(child: impl IntoElement) -> Deferred {
    gpui_kit::deferred(cover(child))
}

/// Counts `child` as an overlay while it is drawn.
pub fn cover(child: impl IntoElement) -> Covering {
    Covering {
        child: child.into_any_element(),
        covers: SCOPE.with(|scope| scope.borrow().last().cloned()),
    }
}

/// An overlay's content; see [`cover`].
pub struct Covering {
    child: AnyElement,
    /// The cached view that builds it, if any.
    covers: Option<Covers>,
}

impl std::fmt::Debug for Covering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Covering")
            .field("scoped", &self.covers.is_some())
            .finish_non_exhaustive()
    }
}

impl IntoElement for Covering {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Covering {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // GPUI prepaints every overlay (deferred draws, the tooltip, the drag) before it paints
        // anything, so whoever reads the count in its paint sees this frame's overlays.
        let reach = reach(bounds);
        match &self.covers {
            Some(covers) => covers.add(reach),
            None => {
                let id = window.window_handle().window_id();
                FRAME.with(|frame| frame.borrow_mut().entry(id).or_default().push(reach));
            }
        }
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use gpui_kit::{point, px, size};

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn a_scope_keeps_its_overlays_until_its_view_renders_again() {
        let covers = Covers::default();
        let badge = rect(100.0, 100.0, 10.0, 10.0);
        assert!(!covers.reaches(&badge));
        let built = scoped(&covers, || cover(gpui_kit::div()));
        assert!(built.covers.is_some(), "built inside the scope");
        covers.add(reach(rect(90.0, 90.0, 40.0, 40.0)));
        assert!(covers.reaches(&badge));
        covers.begin();
        assert!(!covers.reaches(&badge));
        assert!(
            cover(gpui_kit::div()).covers.is_none(),
            "outside any scope: the frame list"
        );
    }

    /// An overlay reaches its own box and as far again on every side, where an anchored one may
    /// shift to; one with no size reaches everywhere.
    #[test]
    fn an_overlay_reaches_its_box_widened_by_its_size() {
        let menu = reach(rect(300.0, 200.0, 100.0, 50.0));
        assert!(
            menu.intersects(&rect(210.0, 160.0, 10.0, 10.0)),
            "a size to the left"
        );
        assert!(
            !menu.intersects(&rect(150.0, 210.0, 10.0, 10.0)),
            "beyond it"
        );
        assert!(
            menu.intersects(&rect(480.0, 290.0, 10.0, 10.0)),
            "a size to the right and below"
        );
        assert!(reach(rect(300.0, 200.0, 0.0, 0.0)).intersects(&rect(5.0, 5.0, 1.0, 1.0)));
    }
}
