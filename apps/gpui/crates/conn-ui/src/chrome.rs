//! Conn's shared panel controls, drawn the same way in every surface (API, Database, MCP,
//! Tasks): the subheader toolbar row, `ToolbarGroup`, ghost icon buttons, the soft input group,
//! underlined section tabs (`ApiTabs`), the checkbox, warning notices and `dropdown-glass` menus.
//!
//! Metrics come from Conn's `index.css` (`--spacing-toolbar: 7.5px`, `--spacing-toolbar-end:
//! 11.5px`, `--toolbar-radius: 9999px`, `--toolbar-group-fill: var(--shell-control)`,
//! `--toolbar-group-border: var(--shell-divider-header)`) and `components/ui/*.tsx`.

use std::time::Duration;

use conn_theme::{Appearance, Tokens};
use gpui_kit::component::h_flex;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyView, App, BoxShadow, ClickEvent, Context, Div, ElementId, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, Render, Role,
    SharedString, SharedUri, Stateful, StatefulInteractiveElement, Styled, Window, div, img, point,
    px,
};

use crate::a11y::ConnA11yExt as _;
use crate::color::to_hsla;
use crate::icons::superhero_icon;
use crate::theme::MONO_FONT;

/// The root of every floating popup that takes the mouse: menus, popovers, cards and modal
/// panels drawn through `deferred`.
///
/// GPUI delivers hover to every element under the pointer unless a hitbox above it blocks the
/// mouse. A popup without one lets the rows *behind* it light up while its own rows are
/// hovered. `floating_surface` blocks the mouse for the whole popup (`occlude`) and keeps a
/// left press from reaching the elements below it. Put it on the visible card, not on a
/// transparent positioning wrapper. Tooltips and the thread hover card stay out of this: they
/// have no hitbox on purpose, so the pointer passes through them.
pub trait FloatingSurfaceExt: InteractiveElement + Sized {
    /// Blocks hover and left presses from reaching the elements behind this popup.
    fn floating_surface(self) -> Self {
        self.occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }
}

impl<T: InteractiveElement + Sized> FloatingSurfaceExt for T {}

/// Default tooltip show delay matching Conn's Base UI `TooltipProvider` (`600ms`).
/// Right-panel control button corner radius (`--control-radius: 6px`).
pub const CONTROL_RADIUS_PX: f32 = 6.0;

pub const TOOLTIP_SHOW_DELAY: Duration = Duration::from_millis(600);
/// Shorter tooltip delay used inside Pull request detail views (`delay={150}`).
pub const TOOLTIP_FAST_DELAY: Duration = Duration::from_millis(150);

/// Visual variant matching Conn's `TooltipPopup` (`components/ui/tooltip.tsx`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TooltipVariant {
    /// Standard UI tooltip: `rounded-md px-2 py-1 text-xs leading-snug max-w-80`.
    Default,
    /// Monospace code tooltip (`variant="code"`): `font-mono text-[11px] leading-relaxed max-w-120`.
    Code,
}

/// Shared Conn `TooltipPopup` view rendered by GPUI's native `.tooltip(...)` hook.
struct ConnTooltip {
    text: SharedString,
    variant: TooltipVariant,
    bg: Hsla,
    fg: Hsla,
    border: Hsla,
    shadow: BoxShadow,
}

impl Render for ConnTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> impl IntoElement {
        let mut popup = div()
            .rounded(px(6.0))
            .border_1()
            .border_color(self.border)
            .bg(self.bg)
            .text_color(self.fg)
            .px(px(8.0))
            .py(px(4.0))
            .shadow(vec![self.shadow.clone()]);

        popup = match self.variant {
            TooltipVariant::Default => popup
                .max_w(px(320.0))
                .text_size(px(12.0))
                .line_height(px(16.5)),
            TooltipVariant::Code => popup
                .max_w(px(480.0))
                .font_family(SharedString::from(MONO_FONT))
                .text_size(px(11.0))
                .line_height(px(17.875)),
        };

        // Offset from the pointer so the popup sits clear of the cursor, matching gpui-kit.
        // An overlay: Core Animation content under it hides while it shows.
        crate::overlay::cover(div().m(px(12.0)).child(popup.child(self.text.clone())))
    }
}

/// Extension trait attaching Conn's `TooltipPopup` to any stateful GPUI element.
pub trait ConnTooltipExt: StatefulInteractiveElement + Sized {
    /// Attaches a standard Conn tooltip with the default `600ms` show delay.
    fn conn_tooltip(self, text: impl Into<SharedString>, tokens: &Tokens) -> Self {
        self.conn_tooltip_with(text, tokens, TooltipVariant::Default, TOOLTIP_SHOW_DELAY)
    }

    /// Attaches a standard Conn tooltip with the fast `150ms` PR detail show delay.
    fn conn_fast_tooltip(self, text: impl Into<SharedString>, tokens: &Tokens) -> Self {
        self.conn_tooltip_with(text, tokens, TooltipVariant::Default, TOOLTIP_FAST_DELAY)
    }

    /// Attaches a monospace code Conn tooltip (`variant="code"`) with `150ms` show delay.
    fn conn_code_tooltip(self, text: impl Into<SharedString>, tokens: &Tokens) -> Self {
        self.conn_tooltip_with(text, tokens, TooltipVariant::Code, TOOLTIP_FAST_DELAY)
    }

    /// Attaches a Conn tooltip with an explicit variant and show delay.
    fn conn_tooltip_with(
        self,
        text: impl Into<SharedString>,
        tokens: &Tokens,
        variant: TooltipVariant,
        delay: Duration,
    ) -> Self {
        let text: SharedString = text.into();
        let bg = to_hsla(tokens.popover);
        let fg = to_hsla(tokens.popover_foreground);
        let border = to_hsla(tokens.border);
        let shadow_alpha = match tokens.appearance {
            Appearance::Dark => 0.24,
            Appearance::Light => 0.10,
        };
        let shadow = BoxShadow {
            color: gpui_kit::hsla(0.0, 0.0, 0.0, shadow_alpha),
            offset: point(px(0.0), px(4.0)),
            blur_radius: px(10.0),
            spread_radius: px(-2.0),
            inset: false,
        };
        self.tooltip_show_delay(delay)
            .tooltip(move |_window, cx| -> AnyView {
                let text = text.clone();
                let shadow = shadow.clone();
                cx.new(|_| ConnTooltip {
                    text,
                    variant,
                    bg,
                    fg,
                    border,
                    shadow,
                })
                .into()
            })
    }
}

impl<E: StatefulInteractiveElement + Sized> ConnTooltipExt for E {}

/// Borrowed actor identity for rendering avatars and tooltip labels without pulling in wire DTOs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvatarActor<'a> {
    pub login: &'a str,
    pub name: Option<&'a str>,
    pub avatar_url: Option<&'a str>,
}

/// Formats an actor's tooltip label matching Conn's `IssueActorLabel`:
/// `"Full Name (@login)"` when a distinct display name exists, otherwise `"login"` or `"ghost"`.
pub fn actor_tooltip_label(actor: Option<AvatarActor<'_>>) -> SharedString {
    match actor {
        Some(actor) => match actor
            .name
            .map(str::trim)
            .filter(|name| !name.is_empty() && *name != actor.login)
        {
            Some(name) => format!("{name} (@{})", actor.login).into(),
            None => actor.login.to_owned().into(),
        },
        None => "ghost".into(),
    }
}

/// First uppercase letter of an actor's login, falling back to `"G"` (`"ghost"`), matching
/// Conn's `IssueActorAvatar`.
pub fn actor_initial(actor: Option<AvatarActor<'_>>) -> String {
    actor
        .and_then(|a| a.login.trim().chars().next())
        .map_or_else(|| "G".to_owned(), |c| c.to_uppercase().to_string())
}

/// Returns a trimmed HTTP(S) URI for an actor's remote avatar, if valid.
fn remote_avatar_uri(actor: Option<AvatarActor<'_>>) -> Option<SharedUri> {
    let raw = actor?.avatar_url?.trim();
    if raw.starts_with("https://") || raw.starts_with("http://") {
        Some(SharedUri::from(raw.to_owned()))
    } else {
        None
    }
}

/// Renders Conn's `IssueActorAvatar` (`pullRequestPresentation.tsx`): circular avatar
/// loaded remotely via GPUI's `img()` (`ObjectFit::Cover`, `bg-muted`) with fallback to the
/// uppercase login initial while loading, on error, or when no `avatar_url` is present.
///
/// `ring_color` draws a 2px circular review-outcome ring around the avatar (`ring-2`).
/// `grayscale` desaturates muted/collapsed timeline avatars (`grayscale`).
pub fn actor_avatar(
    tokens: &Tokens,
    actor: Option<AvatarActor<'_>>,
    size_px: f32,
    ring_color: Option<Hsla>,
    grayscale: bool,
) -> AnyElement {
    let muted_bg = to_hsla(tokens.muted);
    let muted_fg = to_hsla(tokens.muted_foreground);
    let initial: SharedString = actor_initial(actor).into();
    let font_px = (size_px * 0.58).max(9.0);

    let make_fallback = move || -> AnyElement {
        div()
            .flex()
            .flex_shrink_0()
            .size_full()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(muted_bg)
            .text_size(px(font_px))
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted_fg)
            .child(initial.clone())
            .into_any_element()
    };

    let content: AnyElement = if let Some(uri) = remote_avatar_uri(actor) {
        let fallback_loading = make_fallback.clone();
        let fallback_error = make_fallback;
        img(uri)
            .size_full()
            .rounded_full()
            .object_fit(ObjectFit::Cover)
            .grayscale(grayscale)
            .with_loading(fallback_loading)
            .with_fallback(fallback_error)
            .into_any_element()
    } else {
        make_fallback()
    };

    let mut wrapper = div()
        .flex()
        .flex_shrink_0()
        .size(px(size_px))
        .items_center()
        .justify_center()
        .rounded_full()
        .overflow_hidden()
        .bg(muted_bg);
    if let Some(ring) = ring_color {
        wrapper = wrapper.border_2().border_color(ring);
    }
    wrapper.child(content).into_any_element()
}

/// `text-ui`: 13px / 20px.
pub const UI_TEXT_PX: f32 = 13.0;
pub const UI_LINE_HEIGHT_PX: f32 = 20.0;
/// `text-xs`: 12px / 16px.
pub const XS_TEXT_PX: f32 = 12.0;
pub const XS_LINE_HEIGHT_PX: f32 = 16.0;
/// `py-toolbar`, `ps-2`, `pe-toolbar-end`.
pub const TOOLBAR_PAD_Y_PX: f32 = 7.5;
pub const TOOLBAR_PAD_START_PX: f32 = 8.0;
pub const TOOLBAR_PAD_END_PX: f32 = 11.5;
/// Toolbar controls are `h-8`.
pub const CONTROL_HEIGHT_PX: f32 = 32.0;
/// `Button size="icon-xs"` (`sm:size-6`) with a `sm:size-3.5` glyph.
pub const ICON_BUTTON_PX: f32 = 24.0;
pub const ICON_BUTTON_GLYPH_PX: f32 = 14.0;
/// `ApiTabs`: `h-9`, `gap-4`, `ps-4`.
pub const SECTION_TABS_HEIGHT_PX: f32 = 36.0;
/// Row inset used by panel lists (`ps-4`, `px-4`).
pub const ROW_PAD_START_PX: f32 = 16.0;
/// Sidebar geometry shared by search controls and their selectable list rows.
pub const LIST_INLINE_INSET_PX: f32 = 8.0;
pub const SEARCH_LIST_GAP_PX: f32 = 6.0;
pub const LIST_ROW_HEIGHT_PX: f32 = 32.0;
pub const LIST_ROW_GAP_PX: f32 = 2.0;
pub const LIST_ROW_INSET_PX: f32 = 14.0;
pub const LIST_ROW_RADIUS_PX: f32 = 8.0;
/// Conn `StatusDotBadge` (`apps/web/src/components/StatusDotBadge.tsx`) geometry:
/// `6px` solid status dot (`size-1.5`) with a `2px` opaque cutout ring (`10px` outer disc)
/// centered right on the icon's corner (`top: -5px, right: -5px`, half-width / half-height).
pub const STATUS_DOT_INNER_PX: f32 = 6.0;
pub const STATUS_DOT_RING_PX: f32 = 2.0;
pub const STATUS_DOT_OUTER_PX: f32 = STATUS_DOT_INNER_PX + 2.0 * STATUS_DOT_RING_PX;
pub const STATUS_DOT_OFFSET_PX: f32 = -(STATUS_DOT_OUTER_PX / 2.0);
/// `--toolbar-radius` / `--toolbar-control-radius`: the toolbar pill. GPUI clamps it to half
/// the element's shorter side.
pub const PILL_RADIUS_PX: f32 = 9999.0;

/// Alpha-composites a translucent `overlay` over an opaque `backdrop` (`a = 1.0`).
#[must_use]
pub fn composite_over(overlay: conn_theme::Rgba, backdrop: conn_theme::Rgba) -> conn_theme::Rgba {
    let a = overlay.a.clamp(0.0, 1.0);
    conn_theme::Rgba::new(
        overlay.r * a + backdrop.r * (1.0 - a),
        overlay.g * a + backdrop.g * (1.0 - a),
        overlay.b * a + backdrop.b * (1.0 - a),
        1.0,
    )
}

/// Renders Conn's `StatusDotBadge` corner overlay as two nested circles — an opaque `10px` cutout
/// disc (`ring_color`) containing a centered `6px` status dot (`dot_color`) — so the `2px` cutout
/// ring never bleeds `dot_color` underneath a GPUI border.
#[must_use]
pub fn status_dot_cutout(
    dot_color: Hsla,
    ring_color: Hsla,
    hover_ring: Option<(SharedString, Hsla)>,
    bottom: bool,
) -> Div {
    let mut outer = div()
        .absolute()
        .right(px(STATUS_DOT_OFFSET_PX))
        .size(px(STATUS_DOT_OUTER_PX))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(ring_color)
        .child(
            div()
                .size(px(STATUS_DOT_INNER_PX))
                .rounded_full()
                .bg(dot_color),
        );
    outer = if bottom {
        outer.bottom(px(STATUS_DOT_OFFSET_PX))
    } else {
        outer.top(px(STATUS_DOT_OFFSET_PX))
    };
    if let Some((group, hover_bg)) = hover_ring {
        outer = outer.group_hover(group, move |s| s.bg(hover_bg));
    }
    outer
}

/// The surface subheader row (`data-surface-subheader`): `py-toolbar ps-2 pe-toolbar-end
/// gap-2`, with the shell divider under it.
pub fn toolbar_row(tokens: &Tokens) -> Div {
    h_flex()
        .w_full()
        .flex_shrink_0()
        .items_center()
        .gap(px(8.0))
        .py(px(TOOLBAR_PAD_Y_PX))
        .pl(px(TOOLBAR_PAD_START_PX))
        .pr(px(TOOLBAR_PAD_END_PX))
        .border_b_1()
        .border_color(to_hsla(tokens.shell_divider))
}

/// `ToolbarGroup`: a bordered pill cluster of icon buttons (`h-8 px-0.75 gap-0.5`).
pub fn toolbar_group(tokens: &Tokens) -> Div {
    h_flex()
        .flex_shrink_0()
        .h(px(CONTROL_HEIGHT_PX))
        .px(px(3.0))
        .gap(px(2.0))
        .items_center()
        .rounded(px(PILL_RADIUS_PX))
        .bg(to_hsla(tokens.shell_control))
        .border_1()
        .border_color(to_hsla(tokens.shell_divider_header))
}

/// A ghost `icon-xs` button (`[:hover]:bg-accent`). Inside a toolbar group the control radius
/// is the group's pill radius. `disabled` dims it to 64% and drops the click.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon_path: &'static str,
    tokens: &Tokens,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let hover = to_hsla(tokens.shell_highlight);
    let color = to_hsla(tokens.muted_foreground);
    let id = id.into();
    let button = div()
        .id(id.clone())
        .a11y_button(format!("panel.{id}"), icon_action_label(icon_path))
        .flex()
        .flex_shrink_0()
        .size(px(ICON_BUTTON_PX))
        .items_center()
        .justify_center()
        .rounded(px(PILL_RADIUS_PX))
        .child(superhero_icon(icon_path, ICON_BUTTON_GLYPH_PX, color));
    if disabled {
        button.opacity(0.64)
    } else {
        button
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(on_click)
    }
}

/// AX label of an icon-only button, from its glyph (`superhero/refresh.svg` -> `Refresh`).
fn icon_action_label(icon_path: &str) -> String {
    let stem = icon_path
        .rsplit('/')
        .next()
        .unwrap_or(icon_path)
        .trim_end_matches(".svg")
        .replace(['-', '_'], " ");
    let mut chars = stem.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A ghost `xs` text button (`h-6 gap-1 px-[7px] text-xs`, `size-3.5` glyph), such as
/// "Add header".
pub fn text_button(
    id: impl Into<ElementId>,
    icon_path: Option<&'static str>,
    label: impl Into<SharedString>,
    tokens: &Tokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let hover = to_hsla(tokens.shell_highlight);
    let fg = to_hsla(tokens.foreground);
    let id = id.into();
    let label = label.into();
    let mut button = h_flex()
        .id(id.clone())
        .a11y_button(format!("panel.{id}"), label.clone())
        .flex_shrink_0()
        .h(px(24.0))
        .px(px(7.0))
        .gap(px(4.0))
        .items_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .text_color(fg)
        .hover(move |s| s.bg(hover))
        .on_click(on_click);
    if let Some(path) = icon_path {
        button = button.child(superhero_icon(
            path,
            ICON_BUTTON_GLYPH_PX,
            to_hsla(tokens.muted_foreground),
        ));
    }
    button.child(label)
}

/// The soft input group (`InputGroup variant="soft"`): `h-8`, pill radius, `--shell-field`
/// fill, `--shell-divider-header` border, `--shell-control` on hover.
pub fn soft_input_group(tokens: &Tokens) -> Div {
    let hover = to_hsla(tokens.shell_control);
    h_flex()
        .flex_1()
        .min_w_0()
        .h(px(CONTROL_HEIGHT_PX))
        .items_center()
        .rounded(px(PILL_RADIUS_PX))
        .bg(to_hsla(tokens.shell_field))
        .border_1()
        .border_color(to_hsla(tokens.shell_divider_header))
        .text_size(px(UI_TEXT_PX))
        .hover(move |s| s.bg(hover))
}

/// One underlined section tab (`ApiTabs` button) with an optional muted count.
#[derive(Clone, Debug)]
pub struct SectionTab {
    pub id: &'static str,
    pub label: &'static str,
    pub count: Option<usize>,
}

/// `ApiTabs`: underlined section tabs, `h-9 gap-4 ps-4 pe-toolbar-end`, divider below, the
/// active tab marked with a 2px primary bar on the divider. `trailing` sits at the far end.
pub fn section_tabs(
    id: impl Into<SharedString>,
    tokens: &Tokens,
    tabs: &[SectionTab],
    active: &str,
    trailing: Option<AnyElement>,
    on_select: impl Fn(&'static str, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    let id: SharedString = id.into();
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let primary = to_hsla(tokens.primary);
    let mut row = h_flex()
        .w_full()
        .flex_shrink_0()
        .h(px(SECTION_TABS_HEIGHT_PX))
        .items_stretch()
        .gap(px(16.0))
        .pl(px(ROW_PAD_START_PX))
        .pr(px(TOOLBAR_PAD_END_PX))
        .border_b_1()
        .border_color(to_hsla(tokens.shell_divider));
    for tab in tabs {
        let is_active = tab.id == active;
        let on_select = on_select.clone();
        let tab_id = tab.id;
        let mut button = h_flex()
            .id(SharedString::from(format!("{id}-{tab_id}")))
            .a11y_tab(format!("panel.{id}.{tab_id}"), tab.label, is_active)
            .relative()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .text_color(if is_active { fg } else { muted })
            .when(!is_active, |el| el.hover(move |s| s.text_color(fg)))
            .on_click(move |_, window, cx| on_select(tab_id, window, cx))
            .child(tab.label);
        if let Some(count) = tab.count.filter(|count| *count > 0) {
            button = button.child(div().text_color(muted).child(count.to_string()));
        }
        if is_active {
            button = button.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(-1.0))
                    .h(px(2.0))
                    .rounded(px(PILL_RADIUS_PX))
                    .bg(primary),
            );
        }
        row = row.child(button);
    }
    if let Some(trailing) = trailing {
        row = row.child(
            h_flex()
                .ml_auto()
                .min_w_0()
                .items_center()
                .gap(px(8.0))
                .child(trailing),
        );
    }
    row
}

/// Conn's checkbox (`size-4`, 4px radius, `border-input`; checked: primary fill with a
/// `size-3` check).
pub fn checkbox(
    id: impl Into<ElementId>,
    checked: bool,
    tokens: &Tokens,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .size(px(16.0))
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .cursor_pointer()
        .on_click(on_toggle);
    if checked {
        base.bg(to_hsla(tokens.primary)).child(superhero_icon(
            "superhero/check.svg",
            12.0,
            to_hsla(tokens.primary_foreground),
        ))
    } else {
        let fill = match tokens.appearance {
            Appearance::Dark => to_hsla(tokens.input.with_alpha(0.32)),
            Appearance::Light => to_hsla(tokens.background),
        };
        base.bg(fill).border_1().border_color(to_hsla(tokens.input))
    }
}

/// A warning notice (`m-1 rounded-lg bg-warning/10 px-3 py-2 text-ui text-warning`, alert
/// glyph).
pub fn warning_notice(tokens: &Tokens, text: impl Into<SharedString>) -> Div {
    let warning = to_hsla(tokens.warning);
    h_flex()
        .m(px(4.0))
        .items_center()
        .gap(px(8.0))
        .rounded(px(8.0))
        .bg(to_hsla(tokens.warning.with_alpha(0.10)))
        .px(px(12.0))
        .py(px(8.0))
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .text_color(warning)
        .child(superhero_icon("superhero/error-circle.svg", 16.0, warning))
        .child(div().min_w_0().child(text.into()))
}

/// One row of a `dropdown-glass` menu.
pub struct MenuRow {
    pub id: SharedString,
    pub label: SharedString,
    pub mono: bool,
    /// Radio items mark the checked row with `bg-foreground/[0.08]`.
    pub checked: bool,
    pub on_select: Box<dyn Fn(&mut Window, &mut App)>,
}

/// A row list entry: a menu row or a `MenuSeparator`.
impl std::fmt::Debug for MenuRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MenuRow")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("mono", &self.mono)
            .field("checked", &self.checked)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum MenuEntry {
    Row(MenuRow),
    Separator,
}

/// A `dropdown-glass` menu popup anchored `sideOffset={6}` under a 32px trigger at the left
/// edge (`align="start"`), drawn above everything else.
pub fn dropdown_menu(
    id: impl Into<ElementId>,
    tokens: &Tokens,
    entries: Vec<MenuEntry>,
    mono_font: SharedString,
    top_px: f32,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let highlight = to_hsla(tokens.shell_highlight);
    let checked_bg = to_hsla(tokens.foreground.with_alpha(0.08));
    let divider = to_hsla(tokens.foreground.with_alpha(0.08));
    let (offset_y, blur, alpha) = match tokens.appearance {
        Appearance::Dark => (18.0, 44.0, 0.80),
        Appearance::Light => (16.0, 40.0, 0.55),
    };
    let shadow = BoxShadow {
        color: gpui_kit::hsla(0.0, 0.0, 0.0, alpha),
        offset: point(px(0.0), px(offset_y)),
        blur_radius: px(blur),
        spread_radius: px(-18.0),
        inset: false,
    };
    let id = id.into();
    let mut list = div()
        .id(id.clone())
        .a11y(Role::Menu, format!("panel.menu.{id}"), "Menu")
        .flex()
        .flex_col()
        .min_w(px(160.0))
        .max_w(px(320.0))
        .p(px(4.0))
        .rounded(px(12.0))
        .bg(to_hsla(tokens.popover))
        .border_1()
        .border_color(divider)
        .shadow(vec![shadow])
        .floating_surface();
    for entry in entries {
        match entry {
            MenuEntry::Separator => {
                list = list.child(div().mx(px(8.0)).my(px(4.0)).h(px(1.0)).bg(divider));
            }
            MenuEntry::Row(row) => {
                let on_select = row.on_select;
                let ax_id = format!("panel.menu.item.{}", row.id);
                let ax_label = row.label.clone();
                let mut label = div().min_w_0().flex_1().truncate().child(row.label);
                if row.mono {
                    label = label.font_family(mono_font.clone());
                }
                list = list.child(
                    h_flex()
                        .id(row.id)
                        .a11y(Role::MenuItem, ax_id, ax_label)
                        .w_full()
                        .min_h(px(28.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .gap(px(8.0))
                        .items_center()
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .text_size(px(14.0))
                        .line_height(px(20.0))
                        .text_color(fg)
                        .when(row.checked, |el| el.bg(checked_bg))
                        .hover(move |s| s.bg(highlight))
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            on_select(window, cx);
                        })
                        .child(label),
                );
            }
        }
    }
    crate::overlay::deferred(
        div()
            .absolute()
            .top(px(top_px + 6.0))
            .left(px(0.0))
            .child(list),
    )
    .with_priority(2)
    .into_any_element()
}

/// Bold-weight helper kept next to the menu code for `MenuShortcut`-style labels.
pub fn medium(text: impl Into<SharedString>) -> Div {
    div().font_weight(FontWeight::MEDIUM).child(text.into())
}

/// Muted centered placeholder text, as panels show before there is content.
pub fn empty_state(tokens: &Tokens, text: impl Into<SharedString>) -> Div {
    h_flex()
        .flex_1()
        .min_h_0()
        .w_full()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .px(px(ROW_PAD_START_PX))
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .text_color(to_hsla(tokens.muted_foreground))
        .child(text.into())
}

/// `Hsla` of a token with an alpha, for hover fills such as `hover:bg-foreground/4`.
pub fn alpha(color: conn_theme::Rgba, a: f32) -> Hsla {
    to_hsla(color.with_alpha(a))
}

/// Paint order of full-window modals (Settings, the command palette). Popovers, menus and cards
/// use deferred priorities 1 to 7; a modal must draw above all of them (Nick, #321).
pub const MODAL_LAYER_PRIORITY: usize = 9;

#[cfg(test)]
mod tests {
    use super::{AvatarActor, actor_initial, actor_tooltip_label, remote_avatar_uri};

    fn sample_actor<'a>(
        login: &'a str,
        name: Option<&'a str>,
        avatar_url: Option<&'a str>,
    ) -> AvatarActor<'a> {
        AvatarActor {
            login,
            name,
            avatar_url,
        }
    }

    #[test]
    fn actor_helpers_handle_initials_labels_and_remote_uris() {
        assert_eq!(
            actor_initial(None),
            "G",
            "missing actor falls back to ghost"
        );
        let empty_login = sample_actor("   ", None, None);
        assert_eq!(
            actor_initial(Some(empty_login)),
            "G",
            "blank login falls back to G"
        );

        let named = sample_actor(
            "nckrtl",
            Some("Nick"),
            Some("https://avatars.githubusercontent.com/u/1?v=4"),
        );
        assert_eq!(actor_initial(Some(named)), "N", "uppercase initial");
        assert_eq!(
            actor_tooltip_label(Some(named)).as_ref(),
            "Nick (@nckrtl)",
            "tooltip includes full name and login"
        );
        assert!(
            remote_avatar_uri(Some(named)).is_some(),
            "https avatar URI should be accepted"
        );

        let same_name = sample_actor("octocat", Some("octocat"), Some("javascript:alert(1)"));
        assert_eq!(
            actor_tooltip_label(Some(same_name)).as_ref(),
            "octocat",
            "duplicate display name is not repeated"
        );
        assert!(
            remote_avatar_uri(Some(same_name)).is_none(),
            "non-http(s) avatar URLs must be rejected"
        );
    }
}

/// The highlight of a menu row under the pointer or the keyboard. Conn's menus are native macOS
/// menus, which paint the row in the accent colour with white text, so every GPUI menu does the
/// same: the theme's solid `primary` role (`--primary`) and its foreground.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuHighlight {
    pub bg: Hsla,
    /// Text and icon colour of a highlighted row, destructive rows included.
    pub fg: Hsla,
}

impl MenuHighlight {
    #[must_use]
    pub fn new(tokens: &Tokens) -> Self {
        Self {
            bg: crate::theme::hsla(tokens.primary),
            fg: crate::theme::hsla(tokens.primary_foreground),
        }
    }

    /// The `:hover` style of a pointer-only menu row.
    pub fn hover_style(self, style: gpui_kit::StyleRefinement) -> gpui_kit::StyleRefinement {
        style.bg(self.bg).text_color(self.fg)
    }
}

/// `dropdown-glass` popup shadow: `shadow-[0_16px_40px_-18px_rgb(0_0_0/55%)]`,
/// `dark:shadow-[0_18px_44px_-18px_rgb(0_0_0/80%)]` (`menu.tsx`).
#[must_use]
pub fn dropdown_glass_shadow(tokens: &Tokens) -> gpui_kit::BoxShadow {
    let (offset_y, blur, alpha) = match tokens.appearance {
        conn_theme::Appearance::Dark => (18.0, 44.0, 0.80),
        conn_theme::Appearance::Light => (16.0, 40.0, 0.55),
    };
    gpui_kit::BoxShadow {
        color: gpui_kit::hsla(0.0, 0.0, 0.0, alpha),
        offset: gpui_kit::point(px(0.0), px(offset_y)),
        blur_radius: px(blur),
        spread_radius: px(-18.0),
        inset: false,
    }
}

/// `focus-visible:ring-2 ring-inset ring-ring`: the ring a keyboard-focused row shows.
#[must_use]
pub fn focus_ring(tokens: &Tokens) -> gpui_kit::BoxShadow {
    gpui_kit::BoxShadow {
        color: crate::theme::hsla(tokens.ring),
        offset: gpui_kit::point(px(0.0), px(0.0)),
        blur_radius: px(0.0),
        spread_radius: px(2.0),
        inset: true,
    }
}

/// Exposed top corners are 24px, concentric with the 32px pill toolbars and their 8px inset.
const SHELL_TOP_CORNER_PX: f32 = 24.0;

/// Which horizontal edges of an inset card join an adjacent panel across a
/// `1px` two-tone seam divider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CardJoin {
    /// True when a panel sits immediately to the left across a seam divider.
    pub left: bool,
    /// True when a panel sits immediately to the right across a seam divider.
    pub right: bool,
}

impl CardJoin {
    #[must_use]
    pub fn corners(
        self,
        geometry: &conn_theme::ShellGeometry,
    ) -> gpui_kit::Corners<gpui_kit::Pixels> {
        let top = px(SHELL_TOP_CORNER_PX);
        let bottom = px(geometry.shell_corner_px);
        gpui_kit::Corners {
            top_left: if self.left {
                gpui_kit::Pixels::ZERO
            } else {
                top
            },
            bottom_left: if self.left {
                gpui_kit::Pixels::ZERO
            } else {
                bottom
            },
            top_right: if self.right {
                gpui_kit::Pixels::ZERO
            } else {
                top
            },
            bottom_right: if self.right {
                gpui_kit::Pixels::ZERO
            } else {
                bottom
            },
        }
    }
}

/// The shell measures the card content during layout. CEF frames touching its corners
/// use the same radii, even when a toolbar or footer separates one edge from the card.
#[derive(Clone, Debug, Default)]
pub struct CardClip(std::rc::Rc<std::cell::Cell<CardContent>>);

#[derive(Clone, Copy, Debug, Default)]
struct CardContent {
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
    corners: gpui_kit::Corners<gpui_kit::Pixels>,
}

impl CardClip {
    pub fn set(
        &self,
        bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
        corners: gpui_kit::Corners<gpui_kit::Pixels>,
    ) {
        self.0.set(CardContent { bounds, corners });
    }

    #[must_use]
    pub fn frame_corners(
        &self,
        frame: gpui_kit::Bounds<gpui_kit::Pixels>,
    ) -> gpui_kit::Corners<gpui_kit::Pixels> {
        let card = self.0.get();
        let radius = |corner| {
            if frame.corner(corner) == card.bounds.corner(corner) {
                card.corners.corner(corner)
            } else {
                gpui_kit::Pixels::ZERO
            }
        };
        gpui_kit::Corners {
            top_left: radius(gpui_kit::Anchor::TopLeft),
            top_right: radius(gpui_kit::Anchor::TopRight),
            bottom_left: radius(gpui_kit::Anchor::BottomLeft),
            bottom_right: radius(gpui_kit::Anchor::BottomRight),
        }
    }
}

/// The padding between a timeline card's edge and its body.
pub const CARD_INSET_PX: f32 = 3.0;
/// A timeline card's corner radius; its body's is this less the inset.
pub const CARD_RADIUS_PX: f32 = 14.0;
pub const CARD_BODY_RADIUS_PX: f32 = CARD_RADIUS_PX - CARD_INSET_PX;

/// `menu.tsx` popup geometry (`rounded-xl`, `p-1`, `min-w-[10rem]`), rows
/// `min-h-7 rounded-lg px-2 py-1 gap-2 text-sm`.
pub const MENU_RADIUS_PX: f32 = 12.0;
pub const MENU_ROW_RADIUS_PX: f32 = 8.0;
pub const MENU_ROW_HEIGHT_PX: f32 = 28.0;
pub const MENU_MIN_WIDTH_PX: f32 = 180.0;
pub const MENU_FONT_PX: f32 = 14.0;
pub const MENU_LINE_PX: f32 = 20.0;
pub const MENU_ICON_PX: f32 = 16.0;
/// Row icons draw at 80% opacity; disabled rows at 64%.
pub const MENU_ICON_OPACITY: f32 = 0.8;
pub const MENU_DISABLED_OPACITY: f32 = 0.64;

/// Floating `dropdown-glass` menu surface container.
#[must_use]
pub fn menu_surface(id: SharedString, tokens: &Tokens) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_col()
        .min_w(px(MENU_MIN_WIDTH_PX))
        .p(px(4.0))
        .rounded(px(MENU_RADIUS_PX))
        .bg(crate::theme::hsla(tokens.popover))
        .border_1()
        .border_color(crate::theme::hsla(tokens.foreground.with_alpha(0.08)))
        .shadow(vec![dropdown_glass_shadow(tokens)])
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation()
        })
        .on_mouse_down(gpui_kit::MouseButton::Right, |_, _, cx| {
            cx.stop_propagation()
        })
}
