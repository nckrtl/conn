//! GPUI Markdown parser, syntect syntax highlighting, artifact templates, inline chips,
//! link glint animations, and selectable text flows for Conn.

#![forbid(unsafe_code)]

pub mod artifact_template;
pub mod card_face;
pub mod color;
pub mod inline_code;
pub mod link_glint;
pub mod link_hover;
pub mod markdown;
pub mod selection;
pub mod thread_links;

/// Superheroicon path constants shared by Markdown rendering modules.
pub(crate) mod icons {
    pub(crate) const CHECK: &str = "superhero/check.svg";
    pub(crate) const COPY: &str = "superhero/copy.svg";
    pub(crate) const THREADS: &str = "superhero/threads.svg";
    pub(crate) const CARET_DOWN: &str = "superhero/chevron-down.svg";

    pub(crate) fn icon(path: &'static str, size_px: f32, color: gpui_kit::Hsla) -> gpui_kit::Svg {
        conn_ui::icons::superhero_icon(path, size_px, color)
    }
}
