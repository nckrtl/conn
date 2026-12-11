//! Standalone host page for the Files panel's isolated Chromium surface.

use conn_theme::{Appearance, Tokens};
use serde_json::json;
use std::path::Path;

const STYLE: &str = include_str!("../assets/orbit/flow.css");
const RENDERER: &str = include_str!("../assets/orbit/flow.js");

const CANVAS_STYLE: &str = include_str!("../assets/mermaid-canvas.css");
const CANVAS: &str = include_str!("../assets/mermaid-canvas.js");

pub(super) fn page(path: &str, source: &str, tokens: &Tokens, prefix: &str) -> String {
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
        .unwrap_or(name);
    // Escape the JSON payload for an HTML script element. Leave the renderer's JS regexes intact.
    let data = json!({ "key": key, "kind": kind, "src": source })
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
<div id="controls" role="group" aria-label="Diagram zoom" hidden>
<button id="out" aria-label="Zoom out" title="Zoom out (⌘−)">−</button>
<output aria-label="Zoom level"></output>
<button id="in" aria-label="Zoom in" title="Zoom in (⌘+)">+</button>
<button id="fit" title="Fit diagram (⌘0)">Fit</button>
</div>
<script nonce="{nonce}">{RENDERER}</script>
<script nonce="{nonce}">
const {{key, kind, src}} = {data};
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
        let page = page(
            "docs/flows/tool/show.mmd",
            "%% kind: tool.show\nNote over A: </ScRiPt> <br/>",
            &tokens,
            "test",
        );
        assert!(page.contains(r#""key":"tool/show","kind":"tool.show""#));
        assert!(page.contains(r"\u003c/ScRiPt> \u003cbr/>"));
        assert!(page.contains(RENDERER));
        assert_eq!(page.to_ascii_lowercase().matches("</script").count(), 2);
    }
}
