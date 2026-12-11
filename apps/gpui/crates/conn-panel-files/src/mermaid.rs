//! Standalone host page for the Files panel's isolated Chromium surface.
//!
//! The panel draws the chart's title and zoom control natively over the page. The page reports
//! its zoom level through the surface's console prefix, and the panel drives it with [`Command`].

use conn_theme::{Appearance, Tokens};
use serde_json::{Value, json};
use std::path::Path;

const STYLE: &str = include_str!("../assets/orbit/flow.css");
const RENDERER: &str = include_str!("../assets/orbit/flow.js");

const CANVAS_STYLE: &str = include_str!("../assets/mermaid-canvas.css");
const CANVAS: &str = include_str!("../assets/mermaid-canvas.js");

/// Space that fit keeps clear around the chart. The top also clears the panel's floating row
/// of title and controls.
const FIT_TOP_PX: f32 = super::TOOLBAR_PAD_PX + super::TOOLBAR_HEIGHT_PX + super::TOOLBAR_PAD_PX;
const FIT_EDGE_PX: f32 = 12.0;

/// What the panel's title shows for a chart, read from its source as Orbit's renderer reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Chart {
    /// Orbit's chart key: `<folder>/<name>`.
    key: String,
    /// The `%% kind:` line, or the file name without one.
    pub kind: String,
    /// The `%% status:` line: `reviewed` or `draft`.
    pub status: Option<&'static str>,
}

impl Chart {
    pub(super) fn read(path: &str, source: &str) -> Self {
        let path = Path::new(path);
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("chart");
        let family = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str());
        let key = family.map_or_else(|| name.to_owned(), |family| format!("{family}/{name}"));
        let kind = source
            .lines()
            .find_map(|line| {
                let value = line
                    .trim()
                    .strip_prefix("%%")?
                    .trim_start()
                    .strip_prefix("kind:")?
                    .trim();
                (!value.is_empty()).then_some(value)
            })
            .unwrap_or(name)
            .to_owned();
        Self {
            key,
            kind,
            status: status(source),
        }
    }
}

/// Orbit's `/%%\s*status:\s*(reviewed|draft)\b/`.
fn status(source: &str) -> Option<&'static str> {
    source.match_indices("%%").find_map(|(at, _)| {
        let rest = source[at + 2..].trim_start().strip_prefix("status:")?;
        let rest = rest.trim_start();
        ["reviewed", "draft"].into_iter().find(|word| {
            rest.strip_prefix(word).is_some_and(|after| {
                !after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
        })
    })
}

/// What the panel's zoom control asks of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Command {
    ZoomIn,
    ZoomOut,
    Fit,
}

impl Command {
    /// The page script for this command. The page may still be loading or may have failed to
    /// draw the chart, so a missing canvas does nothing.
    pub(super) fn script(self) -> &'static str {
        match self {
            Self::ZoomIn => "window.__connCanvas?.zoomIn()",
            Self::ZoomOut => "window.__connCanvas?.zoomOut()",
            Self::Fit => "window.__connCanvas?.fit()",
        }
    }
}

/// The zoom level a page message reports, in whole percent. Messages are untrusted.
pub(super) fn zoom_percent(message: &Value) -> Option<u16> {
    let percent = message.get("zoom")?.as_u64()?;
    u16::try_from(percent)
        .ok()
        .filter(|percent| (1..=10_000).contains(percent))
}

pub(super) fn page(chart: &Chart, source: &str, tokens: &Tokens, prefix: &str) -> String {
    // Escape the JSON payload for an HTML script element. Leave the renderer's JS regexes intact.
    let data = json!({
        "key": chart.key,
        "kind": chart.kind,
        "src": source,
        "prefix": prefix,
        "inset": {"top": FIT_TOP_PX, "edge": FIT_EDGE_PX},
    })
    .to_string()
    .replace('<', "\\u003c");
    let class = if tokens.appearance == Appearance::Dark {
        "dark"
    } else {
        ""
    };
    let bg = tokens.background;
    let (r, g, b) = (bg.r * 255.0, bg.g * 255.0, bg.b * 255.0);
    // IsolatedSurface supplies a fresh random prefix for each page.
    let nonce = prefix.trim_end_matches(':');
    format!(
        r#"<!doctype html><html class="{class}"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<style>{STYLE}
{CANVAS_STYLE}
body {{background:rgb({r} {g} {b})}}
</style></head><body><main class="flow-at"></main>
<script nonce="{nonce}">{RENDERER}</script>
<script nonce="{nonce}">
const {{key, kind, src, prefix, inset}} = {data};
const send = message => console.log(prefix + JSON.stringify(message));
const host = document.querySelector('.flow-at');
host.dataset.chart = key;
window.orbitFlows = {{charts: {{[key]: {{kind, src}}}}}};
try {{
    window.orbitMountFlows();
    {CANVAS}
}} catch (error) {{
    host.textContent = 'Cannot render this diagram. ' + error.message;
}}
</script></body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_source_preserves_script_like_labels_and_orbit_regexes() {
        let tokens =
            Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("built-in theme"));
        let source = "%% kind: tool.show\nNote over A: </ScRiPt> <br/>";
        let chart = Chart::read("docs/flows/tool/show.mmd", source);
        let page = page(&chart, source, &tokens, "__CONN_DOC_test__:");
        assert!(page.contains(r#""key":"tool/show","kind":"tool.show""#));
        assert!(page.contains(r#""prefix":"__CONN_DOC_test__:""#));
        assert!(page.contains(r"\u003c/ScRiPt> \u003cbr/>"));
        assert!(page.contains(RENDERER));
        assert_eq!(page.to_ascii_lowercase().matches("</script").count(), 2);
        // The panel draws the zoom control natively; the page has none of its own.
        assert!(!page.contains("id=\"controls\""));
    }

    /// The canvas hides the chart's own card and draws its dot pattern across the whole pane,
    /// so both depend on how Orbit's renderer draws that card.
    #[test]
    fn canvas_grid_follows_the_renderers_card() {
        // The card: a filled rect, and a rect filled with the dot pattern. CANVAS_STYLE hides both.
        assert!(RENDERER.contains(r#"<rect class="canvas" width="${W}" height="${H}" rx="14"/>"#));
        assert!(
            RENDERER.contains(r#"<rect width="${W}" height="${H}" rx="14" fill="url(#dots)"/>"#)
        );
        assert!(CANVAS_STYLE.contains(r#".flow-inline svg > .canvas, .flow-inline svg > rect[fill="url(#dots)"] { display: none; }"#));
        // The pattern the canvas grid repeats: one dot at (1.5, 1.5) in every 18-unit tile.
        assert!(RENDERER.contains(
            r#"<pattern id="dots" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern>"#
        ));
        assert!(CANVAS.contains("const GRID = 18;\nconst DOT = 1.5;"));
        assert!(STYLE.contains("--canvas:") && STYLE.contains("--dotc:"));
    }

    #[test]
    fn chart_title_reads_kind_and_status_like_orbit() {
        let chart = Chart::read(
            "docs/flows/tool/sync.mmd",
            "sequenceDiagram\n%% kind: tool.sync\n%%   status:  reviewed\n",
        );
        assert_eq!(chart.kind, "tool.sync");
        assert_eq!(chart.status, Some("reviewed"));

        let chart = Chart::read("diagram.mmd", "sequenceDiagram %%status:draft");
        assert_eq!(chart.kind, "diagram");
        assert_eq!(chart.status, Some("draft"));

        for source in ["%% status: drafted", "%% status: done", "status: draft"] {
            assert_eq!(Chart::read("a.mmd", source).status, None, "{source}");
        }
    }

    #[test]
    fn zoom_messages_are_checked() {
        assert_eq!(zoom_percent(&json!({"zoom": 88})), Some(88));
        assert_eq!(zoom_percent(&json!({"zoom": 1})), Some(1));
        for message in [
            json!({"zoom": 0}),
            json!({"zoom": -5}),
            json!({"zoom": 12.5}),
            json!({"zoom": "88"}),
            json!({"zoom": 70_000}),
            json!({"level": 88}),
            json!([88]),
        ] {
            assert_eq!(zoom_percent(&message), None, "{message}");
        }
    }
}
