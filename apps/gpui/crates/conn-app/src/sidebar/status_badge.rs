//! Only the moving arcs repaint on the spinner clock. Their slots record the visible bounds
//! and scroll clip when the sidebar paints. A sibling view paints them over the cached rows.
use std::{cell::RefCell, rc::Rc};

use gpui_kit::{
    Bounds, ContentMask, Context, Hsla, IntoElement, Pixels, Render, Styled as _, Window, canvas,
    px,
};

#[derive(Clone, Default)]
pub(crate) struct SidebarSpinners {
    visible: Rc<RefCell<Vec<(Bounds<Pixels>, ContentMask<Pixels>, Hsla)>>>,
}

impl SidebarSpinners {
    pub(super) fn begin(&self) {
        self.visible.borrow_mut().clear();
    }

    pub(super) fn slot(&self, color: Hsla) -> impl IntoElement + use<> {
        let visible = self.visible.clone();
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let clip = window.content_mask();
                if clip.bounds.intersects(&bounds) {
                    visible.borrow_mut().push((bounds, clip, color));
                }
            },
        )
        .size(px(10.0))
    }
}

impl Render for SidebarSpinners {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        let visible = self.visible.clone();
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                let arcs = visible.borrow();
                for &(bounds, clip, color) in arcs.iter() {
                    window.with_content_mask(Some(clip), |window| {
                        crate::chat::spinner::paint_arc(bounds, color, window)
                    });
                }
                if !arcs.is_empty() {
                    crate::chat::spinner::schedule_next_frame(window, cx);
                }
            },
        )
        .absolute()
        .inset_0()
    }
}
