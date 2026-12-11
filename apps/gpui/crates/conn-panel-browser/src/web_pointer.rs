//! Route native pointer events through the same rounded bounds as the CEF image.

use std::collections::HashSet;

use gpui_kit::{
    App, Bounds, Context, Corners, CursorStyle, Hitbox, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, WeakEntity, Window,
};

pub(super) fn contains(
    bounds: Bounds<Pixels>,
    corners: Corners<Pixels>,
    at: Point<Pixels>,
) -> bool {
    if !bounds.contains(&at) {
        return false;
    }
    let corners = corners.clamp_radii_for_quad_size(bounds.size);
    let center = bounds.center();
    let radius = match (at.x < center.x, at.y < center.y) {
        (true, true) => corners.top_left,
        (false, true) => corners.top_right,
        (true, false) => corners.bottom_left,
        (false, false) => corners.bottom_right,
    };
    let dx = (radius - (at.x - bounds.left()).min(bounds.right() - at.x)).max(Pixels::ZERO);
    let dy = (radius - (at.y - bounds.top()).min(bounds.bottom() - at.y)).max(Pixels::ZERO);
    f32::from(dx).hypot(f32::from(dy)) <= f32::from(radius)
}

pub(crate) trait WebPointer: Sized + 'static {
    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    );
    fn handle_mouse_up(&mut self, event: &MouseUpEvent);
    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, leave: bool);
    fn handle_scroll(&mut self, event: &ScrollEvent);
}

#[derive(Default)]
struct PointerState {
    pressed: HashSet<MouseButton>,
    inside: bool,
}

pub(crate) fn listen(
    target: WeakEntity<impl WebPointer>,
    hitbox: Hitbox,
    corners: Corners<Pixels>,
    cursor: CursorStyle,
    window: &mut Window,
    cx: &mut App,
) {
    let bounds = hitbox.bounds;
    let id = hitbox.id;
    let inside = move |at| contains(bounds, corners, at);
    if inside(window.mouse_position()) {
        window.set_cursor_style(cursor, &hitbox);
    }
    // Keep the accepted buttons across repaints, until this viewport unmounts.
    let state = window.use_keyed_state(("web-pointer", target.entity_id()), cx, |_, _| {
        PointerState::default()
    });
    window.on_mouse_event({
        let state = state.clone();
        let target = target.clone();
        move |event: &MouseDownEvent, phase, window, cx| {
            if phase.capture() {
                state.update(cx, |pointer, _| pointer.pressed.remove(&event.button));
            } else if id.is_hovered(window) {
                if !inside(event.position) {
                    // The surrounding track_focus div would otherwise focus on mouse down.
                    window.prevent_default();
                } else if !matches!(event.button, MouseButton::Navigate(_)) {
                    state.update(cx, |pointer, _| pointer.pressed.insert(event.button));
                    let _ =
                        target.update(cx, |target, cx| target.handle_mouse_down(event, window, cx));
                }
            }
        }
    });
    window.on_mouse_event({
        let state = state.clone();
        let target = target.clone();
        move |event: &MouseUpEvent, phase, window, cx| {
            if !phase.capture()
                || !state.update(cx, |pointer, _| pointer.pressed.remove(&event.button))
            {
                return;
            }
            let left_page = !(id.is_hovered(window) && inside(event.position))
                && state.read(cx).pressed.is_empty();
            let _ = target.update(cx, |target, _| {
                target.handle_mouse_up(event);
                if left_page {
                    target.handle_mouse_move(
                        &MouseMoveEvent {
                            position: event.position,
                            modifiers: event.modifiers,
                            pressed_button: None,
                        },
                        true,
                    );
                }
            });
        }
    });
    window.on_mouse_event({
        let target = target.clone();
        move |event: &MouseMoveEvent, phase, window, cx| {
            let dragging = event
                .pressed_button
                .is_some_and(|button| state.read(cx).pressed.contains(&button));
            let over = id.is_hovered(window) && inside(event.position);
            // Deliver drags and exits before another control can consume the move.
            if phase.capture() != (dragging || !over) {
                return;
            }
            let was_over = state.read(cx).inside;
            if over != was_over {
                state.update(cx, |pointer, _| pointer.inside = over);
                window.refresh();
            }
            if dragging || over || was_over {
                let _ = target.update(cx, |target, _| {
                    target.handle_mouse_move(event, !dragging && !over)
                });
            }
        }
    });
    window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
        if phase.bubble() && id.should_handle_scroll(window) && inside(event.position) {
            let _ = target.update(cx, |target, _| target.handle_scroll(event));
        }
    });
}
