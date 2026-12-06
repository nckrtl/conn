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
//! An overlay counts in a [`Covers`] while it is drawn. Content a cached view draws registers in
//! that view's own `Covers` ([`scoped`]), which keeps it while the view's frame is reused; the
//! rest registers in its window's frame count, which its reader takes each frame ([`take_frame`]).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, Bounds, Deferred, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Window, WindowId,
};

/// Overlays drawn by one cached view, kept while its frame is reused.
#[derive(Clone, Debug, Default)]
pub struct Covers(Rc<Cell<usize>>);

impl Covers {
    /// Starts the view's render: the overlays it draws now replace the old ones.
    pub fn begin(&self) {
        self.0.set(0);
    }

    /// Whether the view draws an overlay.
    #[must_use]
    pub fn any(&self) -> bool {
        self.0.get() > 0
    }

    fn add(&self) {
        self.0.set(self.0.get() + 1);
    }
}

thread_local! {
    /// The [`Covers`] of the cached views rendering now, innermost last.
    static SCOPE: RefCell<Vec<Covers>> = const { RefCell::new(Vec::new()) };
    /// Overlays drawn outside any scope, by window, since their reader last took them.
    static FRAME: RefCell<HashMap<WindowId, usize>> = RefCell::new(HashMap::new());
}

/// Renders `f` for a cached view: the overlays its content builds count in `covers`.
pub fn scoped<R>(covers: &Covers, f: impl FnOnce() -> R) -> R {
    SCOPE.with(|scope| scope.borrow_mut().push(covers.clone()));
    let result = f();
    SCOPE.with(|scope| scope.borrow_mut().pop());
    result
}

/// How many overlays `window` drew outside any scope since the last call, and starts again.
/// One reader takes them each frame, after every overlay has registered (in its paint).
#[must_use]
pub fn take_frame(window: WindowId) -> usize {
    FRAME.with(|frame| frame.borrow_mut().remove(&window).unwrap_or(0))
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
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // GPUI prepaints every overlay (deferred draws, the tooltip, the drag) before it paints
        // anything, so whoever reads the count in its paint sees this frame's overlays.
        match &self.covers {
            Some(covers) => covers.add(),
            None => {
                let id = window.window_handle().window_id();
                FRAME.with(|frame| *frame.borrow_mut().entry(id).or_default() += 1);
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

    #[test]
    fn a_scope_keeps_its_overlays_until_its_view_renders_again() {
        let covers = Covers::default();
        assert!(!covers.any());
        let built = scoped(&covers, || cover(gpui_kit::div()));
        assert!(built.covers.is_some(), "built inside the scope");
        covers.add();
        assert!(covers.any());
        covers.begin();
        assert!(!covers.any());
        assert!(
            cover(gpui_kit::div()).covers.is_none(),
            "outside any scope: the frame count"
        );
    }
}
