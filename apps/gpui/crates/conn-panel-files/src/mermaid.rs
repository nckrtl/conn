//! Standalone host page for the Files panel's isolated Chromium surface.
//!
//! The panel draws the chart's title and zoom control natively over the page. The page reports
//! its zoom level through the surface's console prefix, and the panel drives it with [`Command`].
//!
//! Annotations: in annotation mode a click on the chart reports an [`Anchor`], a point in the
//! chart's own units with the step and lane under it. The panel asks for the comment natively
//! and saves the pin keyed to the file (`conn-file:<path>`). The page draws the file's pins at
//! their chart points in the same frame as the chart, so they stay on their spot while the
//! canvas pans and zooms.

use conn_contract::support::JsNumber;
use conn_contract::{AnnotationCapture, AnnotationRecord, AnnotationRecordSource};
use conn_state::{AnnotationQueueState, ClaimerTitles, annotation_claimer, annotation_state};
use conn_theme::{Appearance, Rgba, Tokens};
use serde_json::{Map, Value, json};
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
    /// The `%% command:` line: the command the chart describes, such as `instance:create`.
    pub command: Option<String>,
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
        let kind = header(source, "kind:").unwrap_or(name).to_owned();
        Self {
            key,
            kind,
            status: status(source),
            command: header(source, "command:").map(str::to_owned),
        }
    }
}

/// The first `%% <name> <value>` comment line's value, such as `%% kind: tool.sync`.
fn header<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    source.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix("%%")?
            .trim_start()
            .strip_prefix(name)?
            .trim();
        (!value.is_empty()).then_some(value)
    })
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

/// Longest text the panel keeps from a page message.
const MAX_TEXT: usize = 300;
/// Largest chart coordinate the panel accepts from a page message.
const MAX_COORD: f64 = 10_000_000.0;

/// A step of the chart: a message or a note, numbered from 1 as Orbit's step panel numbers it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Step {
    pub number: usize,
    pub label: Option<String>,
    pub detail: Option<String>,
}

/// A participant's lane: its title and subtitle.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Lane {
    pub title: String,
    pub sub: Option<String>,
}

/// Where a click in annotation mode landed, as the page reports it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Anchor {
    /// The point in the chart's own units (its SVG user space). The pin stays on it.
    pub x: f64,
    pub y: f64,
    /// Where the click was in the pane, in pixels: the comment card opens beside it.
    pub pane_x: f32,
    pub pane_y: f32,
    /// The step under the click, or the nearest one in its row.
    pub step: Option<Step>,
    /// The lane under the click.
    pub lane: Option<Lane>,
}

fn text(value: Option<&Value>) -> Option<String> {
    let text = value?
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then(|| text.chars().take(MAX_TEXT).collect())
}

fn coord(value: Option<&Value>, max: f64) -> Option<f64> {
    value?.as_f64().filter(|v| v.is_finite() && v.abs() <= max)
}

impl Anchor {
    /// The anchor a page message reports (`{"annotate": {...}}`). Messages are untrusted.
    pub(super) fn from_message(message: &Value) -> Option<Self> {
        let at = message.get("annotate")?;
        let step = at.get("step").filter(|s| s.is_object()).and_then(|step| {
            let index = usize::try_from(step.get("index")?.as_u64()?).ok()?;
            (index < 100_000).then(|| Step {
                number: index + 1,
                label: text(step.get("label")),
                detail: text(step.get("detail")),
            })
        });
        let lane = at.get("lane").filter(|l| l.is_object()).and_then(|lane| {
            Some(Lane {
                title: text(lane.get("title"))?,
                sub: text(lane.get("sub")),
            })
        });
        let pane = |key| coord(at.get(key), 100_000.0).map(|v| v as f32);
        Some(Self {
            x: coord(at.get("x"), MAX_COORD)?,
            y: coord(at.get("y"), MAX_COORD)?,
            pane_x: pane("sx")?,
            pane_y: pane("sy")?,
            step,
            lane,
        })
    }

    /// What the comment card and the queue call the spot: the step, else the lane.
    pub(super) fn element(&self) -> String {
        match (&self.step, &self.lane) {
            (Some(step), _) => match &step.label {
                Some(label) => format!("Step {} · {label}", step.number),
                None => format!("Step {}", step.number),
            },
            (None, Some(lane)) => format!("{} lane", lane.title),
            (None, None) => "Diagram canvas".to_owned(),
        }
    }
}

/// Where the page's annotation pin moved to in the pane (`{"draftAt": [x, y]}`), or `None`
/// when the message is about something else. `Some(None)`: the pin is out of view.
pub(super) fn draft_position(message: &Value) -> Option<Option<(f32, f32)>> {
    let at = message.get("draftAt")?;
    let point = at.as_array().and_then(|xy| match xy.as_slice() {
        [x, y] => Some((
            coord(Some(x), 100_000.0)? as f32,
            coord(Some(y), 100_000.0)? as f32,
        )),
        _ => None,
    });
    Some(point)
}

/// The 1-based line of step `number`, and its text, counted as Orbit's renderer makes steps:
/// every message and `Note over` line after `sequenceDiagram` is the next step.
pub(super) fn step_line(source: &str, number: usize) -> Option<(usize, &str)> {
    let mut started = false;
    let mut steps = 0;
    for (index, raw) in source.split('\n').enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if !started {
            started = line == "sequenceDiagram";
            continue;
        }
        if line == "autonumber"
            || line == "end"
            || is_participant(line)
            || starts_word(line, &["alt", "loop", "opt", "par", "else", "and"])
        {
            continue;
        }
        if is_note(line) || is_message(line) {
            steps += 1;
            if steps == number {
                return Some((index + 1, line));
            }
        }
    }
    None
}

/// JavaScript's `\w`.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `^(<word>)\b`: the line starts with one of `words`, then a non-word character or its end.
fn starts_word(line: &str, words: &[&str]) -> bool {
    words.iter().any(|word| {
        line.strip_prefix(word)
            .is_some_and(|rest| !rest.starts_with(is_word))
    })
}

/// Splits off a leading run of word characters, which must not be empty.
fn word(text: &str) -> Option<(&str, &str)> {
    let end = text.find(|c| !is_word(c)).unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// `^participant\s+(\w+)(?:\s+as\s+(.+))?$`.
fn is_participant(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("participant") else {
        return false;
    };
    let trimmed = rest.trim_start();
    if trimmed.len() == rest.len() {
        return false;
    }
    let Some((_, rest)) = word(trimmed) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let after = rest.trim_start();
    after.len() < rest.len()
        && after.strip_prefix("as").is_some_and(|alias| {
            let alias_text = alias.trim_start();
            alias_text.len() < alias.len() && !alias_text.is_empty()
        })
}

/// `^Note\s+over\s+([\w,\s]+):\s*(.+)$` on a trimmed line.
fn is_note(line: &str) -> bool {
    fn gap(text: &str) -> Option<&str> {
        let trimmed = text.trim_start();
        (trimmed.len() < text.len()).then_some(trimmed)
    }
    let Some(rest) = line.strip_prefix("Note").and_then(gap) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("over").and_then(gap) else {
        return false;
    };
    let Some((names, text)) = rest.split_once(':') else {
        return false;
    };
    !names.is_empty()
        && names
            .chars()
            .all(|c| is_word(c) || c == ',' || c.is_whitespace())
        && !text.is_empty()
}

/// Orbit's `MESSAGE`: `^(\w+)\s*(-->>|->>|--x|-x|--\)|-\))\s*(\w+)\s*:\s*(.+)$` on a trimmed line.
fn is_message(line: &str) -> bool {
    let Some((_, rest)) = word(line) else {
        return false;
    };
    let rest = rest.trim_start();
    ["-->>", "->>", "--x", "-x", "--)", "-)"]
        .iter()
        .any(|arrow| {
            rest.strip_prefix(arrow)
                .and_then(|rest| word(rest.trim_start()))
                .and_then(|(_, rest)| rest.trim_start().strip_prefix(':'))
                .is_some_and(|text| !text.is_empty())
        })
}

/// The line of the anchor's step, when it surely is the step's: the line shows its label.
/// Labels with markup are shown decoded, so they cannot be checked against the line.
fn anchor_line<'a>(source: &'a str, anchor: &Anchor) -> Option<(usize, &'a str)> {
    let step = anchor.step.as_ref()?;
    step_line(source, step.number).filter(|(_, text)| {
        step.label
            .as_deref()
            .is_none_or(|label| text.contains(label) || label.contains(['<', '>', '&']))
    })
}

/// Where a pin sits in its file: `<path>:<line>` of its step, else the path.
pub(super) fn location(path: &str, source: &str, anchor: &Anchor) -> String {
    match anchor_line(source, anchor) {
        Some((line, _)) => format!("{path}:{line}"),
        None => path.to_owned(),
    }
}

/// The annotation for a pin at `anchor` on the chart drawn from `path` (from the project root).
pub(super) fn capture(
    id: String,
    comment: String,
    path: &str,
    chart: &Chart,
    source: &str,
    anchor: &Anchor,
) -> AnnotationCapture {
    let mut diagram = Map::new();
    diagram.insert("v".into(), json!(1));
    diagram.insert("file".into(), json!(path));
    diagram.insert("x".into(), json!(anchor.x));
    diagram.insert("y".into(), json!(anchor.y));
    diagram.insert("kind".into(), json!(chart.kind));
    if let Some(command) = &chart.command {
        diagram.insert("command".into(), json!(command));
    }
    if let Some(step) = &anchor.step {
        let mut entry = json!({"number": step.number});
        if let Some(label) = &step.label {
            entry["label"] = json!(label);
        }
        if let Some(detail) = &step.detail {
            entry["detail"] = json!(detail);
        }
        if let Some((line, text)) = anchor_line(source, anchor) {
            entry["line"] = json!(line);
            entry["source"] = json!(text.chars().take(MAX_TEXT).collect::<String>());
        }
        diagram.insert("step".into(), entry);
    }
    if let Some(lane) = &anchor.lane {
        let mut entry = json!({"title": lane.title});
        if let Some(sub) = &lane.sub {
            entry["sub"] = json!(sub);
        }
        diagram.insert("lane".into(), entry);
    }
    let metadata = std::iter::once((DIAGRAM_KEY.to_owned(), Value::Object(diagram))).collect();
    AnnotationCapture {
        id,
        comment,
        source: Some(AnnotationRecordSource::Browser),
        url: Some(conn_state::file_annotation_url(path)),
        pathname: Some(path.to_owned()),
        element: Some(anchor.element()),
        element_path: Some(location(path, source, anchor)),
        x: None,
        y: None,
        width: None,
        height: None,
        bounding_box: None,
        is_fixed: None,
        timestamp: Some(JsNumber(now_ms())),
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: None,
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: Some(metadata),
        screenshot: None,
    }
}

/// The capture's `metadata` key for the pin's place in the chart.
const DIAGRAM_KEY: &str = "connDiagram";
fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// The pins the page draws for the file at `path`: every annotation on it that is not done,
/// and done ones too while the panel annotates, as browser pins show. Each sits at its chart
/// point. A pin in progress names the thread working on it (`claimedBy`).
pub(super) fn pins(
    records: &[AnnotationRecord],
    claimers: &ClaimerTitles,
    path: &str,
    annotating: bool,
) -> Value {
    let url = conn_state::file_annotation_url(path);
    let pins: Vec<Value> = records
        .iter()
        .filter(|record| record.url.as_deref() == Some(url.as_str()))
        .filter_map(|record| {
            let state = annotation_state(record);
            if state == AnnotationQueueState::Done && !annotating {
                return None;
            }
            let at = record.metadata.as_ref()?.get(DIAGRAM_KEY)?;
            let point = (
                coord(at.get("x"), MAX_COORD)?,
                coord(at.get("y"), MAX_COORD)?,
            );
            let number = record.number.0.round() as i64;
            let mut pin = json!({
                "id": record.id,
                "number": number,
                "state": match state {
                    AnnotationQueueState::Waiting => "waiting",
                    AnnotationQueueState::Working => "working",
                    AnnotationQueueState::Done => "done",
                    AnnotationQueueState::Question => "question",
                },
                "x": point.0,
                "y": point.1,
                "comment": record.comment.chars().take(MAX_TEXT).collect::<String>(),
            });
            if let Some(claimer) = annotation_claimer(record, claimers) {
                pin["claimedBy"] = Value::String(claimer.chars().take(MAX_TEXT).collect());
            }
            Some(pin)
        })
        .collect();
    Value::Array(pins)
}

/// Page scripts for the annotation layer. Each runs only once the canvas is up.
pub(super) fn pins_script(pins: &Value) -> String {
    format!("window.__connCanvas?.setPins({pins})")
}

pub(super) fn annotating_script(on: bool) -> String {
    format!("window.__connCanvas?.setAnnotating({on})")
}

pub(super) const CLEAR_DRAFT_SCRIPT: &str = "window.__connCanvas?.clearDraft()";

/// `rgb(r g b / a)` for a theme colour.
fn css(color: Rgba) -> String {
    format!(
        "rgb({} {} {} / {})",
        color.r * 255.0,
        color.g * 255.0,
        color.b * 255.0,
        color.a
    )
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
    // Pins take the native pins' colours.
    let pin_colors = format!(
        "--pin:{};--pin-fg:{};--pin-question:{};--pin-question-fg:{};--pin-done:{};\
         --pin-done-fg:{};--pin-ring:{};--pin-card:{};--pin-card-fg:{}",
        css(tokens.primary),
        css(tokens.primary_foreground),
        css(tokens.warning),
        css(tokens.warning_foreground),
        css(tokens.muted),
        css(tokens.muted_foreground),
        css(tokens.background),
        css(tokens.popover),
        css(tokens.popover_foreground),
    );
    // IsolatedSurface supplies a fresh random prefix for each page.
    let nonce = prefix.trim_end_matches(':');
    format!(
        r#"<!doctype html><html class="{class}"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<style>{STYLE}
{CANVAS_STYLE}
body {{background:rgb({r} {g} {b})}}
:root {{{pin_colors}}}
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

    /// A chart with every statement Orbit draws: lane comments, explanations, blocks, notes
    /// and each arrow. A participant may be named like a block keyword's prefix.
    const STEPS: &str = "sequenceDiagram
%% kind: tool.sync
%% command: tool:sync
autonumber
  %% lane CLI icon=terminal tone=gray
participant CLI as CLI / MCP
participant GW as Gateway<br/>Laravel API
participant altitude
CLI->>GW: Sync the tool
%%> Why it starts.
alt the tool is known
  GW-->>CLI: 200 OK<br/>tool id
else unknown
  Note over GW,CLI: Refuse &lt;it&gt;
end
loop every 2 s
  altitude -x GW: ping
  GW--)altitude: pong
end
CLI-)CLI: done
";

    #[test]
    fn step_lines_follow_orbits_rows() {
        let line = |n| step_line(STEPS, n);
        assert_eq!(line(1), Some((9, "CLI->>GW: Sync the tool")));
        assert_eq!(line(2), Some((12, "GW-->>CLI: 200 OK<br/>tool id")));
        assert_eq!(line(3), Some((14, "Note over GW,CLI: Refuse &lt;it&gt;")));
        assert_eq!(line(4), Some((17, "altitude -x GW: ping")));
        assert_eq!(line(5), Some((18, "GW--)altitude: pong")));
        assert_eq!(line(6), Some((20, "CLI-)CLI: done")));
        assert_eq!(line(7), None);
        assert_eq!(line(0), None);
        // Before `sequenceDiagram` nothing is a step.
        assert_eq!(
            step_line("A->>B: x\nsequenceDiagram\nA->>B: y", 1),
            Some((3, "A->>B: y"))
        );
        // Not steps: a message without text, a note without a lane.
        assert_eq!(
            step_line("sequenceDiagram\nA->>B:\nNote over : x\nA->>B: y", 1),
            Some((4, "A->>B: y"))
        );
    }

    #[test]
    fn chart_reads_its_command() {
        let chart = Chart::read("docs/flows/tool/sync.mmd", STEPS);
        assert_eq!(chart.kind, "tool.sync");
        assert_eq!(chart.command.as_deref(), Some("tool:sync"));
        assert_eq!(Chart::read("a.mmd", "sequenceDiagram").command, None);
    }

    fn annotate(at: Value) -> Option<Anchor> {
        Anchor::from_message(&json!({ "annotate": at }))
    }

    #[test]
    fn annotate_messages_are_checked() {
        let anchor = annotate(json!({
            "x": 412.5, "y": -30, "sx": 120, "sy": 240,
            "step": {"index": 1, "label": "  200   OK ", "detail": "tool id"},
            "lane": {"title": "Gateway", "sub": "Laravel API"},
        }))
        .expect("a click on a step");
        assert_eq!(
            (anchor.x, anchor.y, anchor.pane_x, anchor.pane_y),
            (412.5, -30.0, 120.0, 240.0)
        );
        assert_eq!(
            anchor.step,
            Some(Step {
                number: 2,
                label: Some("200 OK".into()),
                detail: Some("tool id".into())
            })
        );
        assert_eq!(anchor.element(), "Step 2 · 200 OK");

        let anchor = annotate(
            json!({"x": 1, "y": 2, "sx": 3, "sy": 4, "step": {"index": -1},
            "lane": {"title": "Gateway"}}),
        )
        .expect("a click on a lane");
        assert_eq!(anchor.step, None);
        assert_eq!(anchor.element(), "Gateway lane");
        let anchor = annotate(
            json!({"x": 1, "y": 2, "sx": 3, "sy": 4, "step": {"index": 100_000},
            "lane": {"sub": "only"}}),
        )
        .expect("a click on the canvas");
        assert_eq!((&anchor.step, &anchor.lane), (&None, &None));
        assert_eq!(anchor.element(), "Diagram canvas");
        let long = annotate(json!({"x": 1, "y": 2, "sx": 3, "sy": 4,
            "step": {"index": 0, "label": "x".repeat(1000)}}))
        .expect("a long label");
        assert_eq!(
            long.step.and_then(|s| s.label).map(|l| l.len()),
            Some(MAX_TEXT)
        );

        for junk in [
            json!({"x": "1", "y": 2, "sx": 3, "sy": 4}),
            json!({"y": 2, "sx": 3, "sy": 4}),
            json!({"x": 1e12, "y": 2, "sx": 3, "sy": 4}),
            json!({"x": 1, "y": 2, "sx": 3}),
            json!([1, 2]),
        ] {
            assert_eq!(annotate(junk.clone()), None, "{junk}");
        }
        assert_eq!(Anchor::from_message(&json!({"zoom": 80})), None);
        assert_eq!(
            draft_position(&json!({"draftAt": [10.4, 20]})),
            Some(Some((10.4, 20.0)))
        );
        assert_eq!(draft_position(&json!({"draftAt": null})), Some(None));
        assert_eq!(draft_position(&json!({"draftAt": [1, "2"]})), Some(None));
        assert_eq!(draft_position(&json!({"zoom": 80})), None);
    }

    #[test]
    fn a_pin_is_keyed_to_its_file_with_the_step_and_header() {
        let chart = Chart::read("docs/flows/tool/sync.mmd", STEPS);
        let anchor = annotate(json!({"x": 300, "y": 180, "sx": 5, "sy": 6,
            "step": {"index": 1, "label": "200 OK", "detail": "tool id"},
            "lane": {"title": "Gateway", "sub": "Laravel API"}}))
        .expect("an anchor");
        let capture = capture(
            "diagram-ann-1".into(),
            "Say which tool".into(),
            "docs/flows/tool/sync.mmd",
            &chart,
            STEPS,
            &anchor,
        );
        assert_eq!(
            capture.url.as_deref(),
            Some("conn-file:docs/flows/tool/sync.mmd")
        );
        assert_eq!(
            capture.pathname.as_deref(),
            Some("docs/flows/tool/sync.mmd")
        );
        assert_eq!(capture.element.as_deref(), Some("Step 2 · 200 OK"));
        assert_eq!(
            capture.element_path.as_deref(),
            Some("docs/flows/tool/sync.mmd:12")
        );
        assert_eq!(capture.source, Some(AnnotationRecordSource::Browser));
        let metadata = serde_json::to_value(capture.metadata).expect("metadata");
        assert_eq!(
            metadata,
            json!({"connDiagram": {
                "v": 1, "file": "docs/flows/tool/sync.mmd", "x": 300.0, "y": 180.0,
                "kind": "tool.sync", "command": "tool:sync",
                "step": {"number": 2, "label": "200 OK", "detail": "tool id", "line": 12,
                         "source": "GW-->>CLI: 200 OK<br/>tool id"},
                "lane": {"title": "Gateway", "sub": "Laravel API"},
            }})
        );

        // A line that does not show the step's label is not given as its line.
        let wrong = annotate(json!({"x": 0, "y": 0, "sx": 0, "sy": 0,
            "step": {"index": 1, "label": "Something else"}}))
        .expect("an anchor");
        assert_eq!(location("f.mmd", STEPS, &wrong), "f.mmd");
        // A label with markup is shown decoded, so its line is trusted.
        let note = annotate(json!({"x": 0, "y": 0, "sx": 0, "sy": 0,
            "step": {"index": 2, "label": "Refuse <it>"}}))
        .expect("an anchor");
        assert_eq!(location("f.mmd", STEPS, &note), "f.mmd:14");
    }

    fn record(id: &str, url: &str, status: &str, at: Option<(f64, f64)>) -> AnnotationRecord {
        let mut record = json!({
            "id": id, "comment": format!("about {id}"), "source": "browser", "url": url,
            "projectId": "p", "number": 3, "revision": 1, "status": status,
            "hasScreenshot": false, "createdAt": "2026-12-11T12:00:00Z",
        });
        if let Some((x, y)) = at {
            record["metadata"] = json!({"connDiagram": {"v": 1, "x": x, "y": y}});
        }
        serde_json::from_value(record).expect("a record")
    }

    #[test]
    fn pins_are_the_files_open_annotations_at_their_chart_points() {
        let url = "conn-file:docs/a.mmd";
        let records = [
            record("waiting", url, "todo", Some((10.0, 20.0))),
            record("done", url, "done", Some((1.0, 2.0))),
            record(
                "other-file",
                "conn-file:docs/b.mmd",
                "todo",
                Some((1.0, 2.0)),
            ),
            record(
                "page",
                "http://localhost:3000/a.mmd",
                "todo",
                Some((1.0, 2.0)),
            ),
            record("no-point", url, "todo", None),
        ];
        assert_eq!(
            pins(&records, &ClaimerTitles::new(), "docs/a.mmd", false),
            json!([{"id": "waiting", "number": 3, "state": "waiting", "x": 10.0, "y": 20.0,
                    "comment": "about waiting"}])
        );
        let annotating = pins(&records, &ClaimerTitles::new(), "docs/a.mmd", true);
        let ids: Vec<_> = annotating
            .as_array()
            .expect("pins")
            .iter()
            .map(|pin| pin["id"].as_str().expect("an id"))
            .collect();
        assert_eq!(ids, ["waiting", "done"]);
        // The page script carries the pins as a JS literal.
        assert!(pins_script(&annotating).starts_with("window.__connCanvas?.setPins([{"));
    }

    #[test]
    fn a_pin_in_progress_names_the_thread_working_on_it() {
        let url = "conn-file:docs/a.mmd";
        let mut held = record("held", url, "in_progress", Some((10.0, 20.0)));
        held.claimed_by_thread_id = Some("t-1".to_owned());
        let mut gone = record("gone", url, "in_progress", Some((5.0, 5.0)));
        gone.claimed_by_thread_id = Some("t-gone".to_owned());
        let waiting = record("waiting", url, "todo", Some((1.0, 2.0)));
        let titles = ClaimerTitles::from([("t-1".to_owned(), "Fix the flow".to_owned())]);
        let pins = pins(&[held, gone, waiting], &titles, "docs/a.mmd", false);
        let claimed: Vec<_> = pins
            .as_array()
            .expect("pins")
            .iter()
            .map(|pin| {
                (
                    pin["id"].as_str(),
                    pin.get("claimedBy").and_then(Value::as_str),
                )
            })
            .collect();
        assert_eq!(
            claimed,
            [
                (Some("held"), Some("Fix the flow")),
                (Some("gone"), Some(conn_state::UNKNOWN_CLAIMER)),
                (Some("waiting"), None),
            ]
        );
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
