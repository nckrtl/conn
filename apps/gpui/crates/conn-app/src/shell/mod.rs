//! Conn window shell primitives: inset cards and full-height two-tone dividers.
//!
//! Follows `docs/design-spec.md` §1 and `apps/web/src/index.css`:
//! - Outer shell inset: `4px` (`ShellGeometry::shell_inset_px`).
//! - Inset cards have 24px exposed top corners, concentric with the 32px pill
//!   toolbars and their 8px inset. The 14px bottom corners stay concentric
//!   with the 18px window radius (`ShellGeometry::shell_corner_px`).
//! - Exposed card edges carry a `0.5px` `shell_inner_border`; joined panel
//!   edges drop their border so the single `1px` two-tone divider owns the seam.
//! - Full-height `1px` dividers paint `shell_divider_header` through the top
//!   `44px` header band and `shell_divider` below.

use std::{cell::Cell, rc::Rc};

use conn_theme::{ShellGeometry, Tokens};
use gpui_kit::{Anchor, Bounds, Corners, Div, ParentElement as _, Pixels, Styled as _, div, px};

use crate::theme::hsla;

/// Width of the leftmost workspace rail (`w-13.5` = `54px` in `WorkspaceRail.tsx`).
pub(crate) const WORKSPACE_RAIL_WIDTH_PX: f32 = 54.0;
/// Left inset reserving space for macOS traffic lights when the sidebar is collapsed.
pub(crate) const MACOS_TRAFFIC_LIGHTS_INSET_PX: f32 = 90.0;
/// Half-pixel inner panel border width (`0.5px` on exposed edges).
pub(crate) const INNER_BORDER_PX: f32 = 0.5;
/// Full-height seam divider width (`1px`).
pub(crate) const DIVIDER_WIDTH_PX: f32 = 1.0;
/// Exposed top corners are 24px, concentric with the 32px pill toolbars and their 8px inset.
const SHELL_TOP_CORNER_PX: f32 = 24.0;

/// Which horizontal edges of an inset card join an adjacent panel across a
/// `1px` two-tone seam divider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CardJoin {
    /// True when a panel sits immediately to the left across a seam divider.
    pub(crate) left: bool,
    /// True when a panel sits immediately to the right across a seam divider.
    pub(crate) right: bool,
}

impl CardJoin {
    pub(crate) fn corners(self, geometry: &ShellGeometry) -> Corners<Pixels> {
        let top = px(SHELL_TOP_CORNER_PX);
        let bottom = px(geometry.shell_corner_px);
        Corners {
            top_left: if self.left { Pixels::ZERO } else { top },
            bottom_left: if self.left { Pixels::ZERO } else { bottom },
            top_right: if self.right { Pixels::ZERO } else { top },
            bottom_right: if self.right { Pixels::ZERO } else { bottom },
        }
    }
}

/// The shell measures the card content during layout. CEF frames touching its corners
/// use the same radii, even when a toolbar or footer separates one edge from the card.
#[derive(Clone, Debug, Default)]
pub(crate) struct CardClip(Rc<Cell<CardContent>>);

#[derive(Clone, Copy, Debug, Default)]
struct CardContent {
    bounds: Bounds<Pixels>,
    corners: Corners<Pixels>,
}

impl CardClip {
    pub(crate) fn set(&self, bounds: Bounds<Pixels>, corners: Corners<Pixels>) {
        self.0.set(CardContent { bounds, corners });
    }

    pub(crate) fn frame_corners(&self, frame: Bounds<Pixels>) -> Corners<Pixels> {
        let card = self.0.get();
        let radius = |corner| {
            if frame.corner(corner) == card.bounds.corner(corner) {
                card.corners.corner(corner)
            } else {
                Pixels::ZERO
            }
        };
        Corners {
            top_left: radius(Anchor::TopLeft),
            top_right: radius(Anchor::TopRight),
            bottom_left: radius(Anchor::BottomLeft),
            bottom_right: radius(Anchor::BottomRight),
        }
    }
}

/// Builds a `shell-inner-panel` card: painted with `tokens.shell_inner_fill`,
/// inset `4px` from exposed window edges, `24px` top / `14px` bottom corner
/// radii on unjoined sides, and a `0.5px` `tokens.shell_inner_border` on
/// exposed edges only.
#[must_use]
pub(crate) fn inset_card(tokens: &Tokens, geometry: &ShellGeometry, join: CardJoin) -> Div {
    let inset = px(geometry.shell_inset_px);
    let corners = join.corners(geometry);
    let border = px(INNER_BORDER_PX);

    let mut card = div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .bg(hsla(tokens.shell_inner_fill))
        .mb(inset)
        .border_color(hsla(tokens.shell_inner_border))
        .border_t(border)
        .border_b(border)
        .rounded_tl(corners.top_left)
        .rounded_tr(corners.top_right)
        .rounded_bl(corners.bottom_left)
        .rounded_br(corners.bottom_right);

    if join.left {
        card = card.border_l(px(0.0));
    } else {
        card = card.ml(inset).border_l(border);
    }

    if join.right {
        card = card.border_r(px(0.0));
    } else {
        card = card.mr(inset).border_r(border);
    }

    card
}

/// Builds a full-height `1px` two-tone vertical seam divider between adjacent
/// shell columns: `shell_divider_header` for the top `44px`, `shell_divider`
/// below.
#[must_use]
pub(crate) fn two_tone_divider(tokens: &Tokens, geometry: &ShellGeometry) -> Div {
    div()
        .flex()
        .flex_col()
        .w(px(DIVIDER_WIDTH_PX))
        .h_full()
        .flex_shrink_0()
        .child(
            div()
                .w_full()
                .h(px(geometry.header_height_px))
                .flex_shrink_0()
                .bg(hsla(tokens.shell_divider_header)),
        )
        .child(div().w_full().flex_1().bg(hsla(tokens.shell_divider)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::point;

    #[test]
    fn a_browser_toolbar_or_footer_keeps_its_join_with_the_frame_square() {
        let card = Bounds::from_corners(point(px(4.0), px(44.0)), point(px(804.0), px(644.0)));
        let corners = CardJoin::default().corners(&ShellGeometry::default());
        let clip = CardClip::default();
        clip.set(card, corners);

        let below_toolbar =
            Bounds::from_corners(card.origin + point(px(0.0), px(44.0)), card.bottom_right());
        assert_eq!(
            clip.frame_corners(below_toolbar),
            Corners {
                bottom_left: corners.bottom_left,
                bottom_right: corners.bottom_right,
                ..Default::default()
            }
        );
        let above_footer =
            Bounds::from_corners(card.origin, card.bottom_right() - point(px(0.0), px(32.0)));
        assert_eq!(
            clip.frame_corners(above_footer),
            Corners {
                top_left: corners.top_left,
                top_right: corners.top_right,
                ..Default::default()
            }
        );
    }
}
