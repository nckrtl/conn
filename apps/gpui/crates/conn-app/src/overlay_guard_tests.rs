//! Every overlay hides the turning glyphs.
//!
//! The turning glyphs are Core Animation layers above every GPUI pixel (`crate::turning`), so
//! an overlay GPUI draws over them must say it is there, or the glyphs float over it. GPUI draws
//! an overlay in one of four ways, and each has one way through:
//!
//! - a deferred draw (menus, popovers, hover cards, pins): `conn_ui::overlay::deferred`;
//! - a tooltip: `conn_ui::chrome::ConnTooltipExt`, whose view is a `conn_ui::overlay::cover`;
//! - a root overlay (menus, modals, the palette): `ConnApp`'s `overlays` list, after the
//!   turning host, which sets the host covered;
//! - a drag ghost: nothing to do, `App::has_active_drag` tells the host.
//!
//! These tests read the source and fail on an overlay that bypasses its way: a forgotten one
//! fails here, not on screen.

use std::path::{Path, PathBuf};

/// The source files of `conn-app`, `conn-ui`, `conn-markdown`, `conn-settings-ui`,
/// `conn-annotations`, `conn-panel-browser`, and `conn-panel-device`, without test-only files.
fn sources() -> Vec<(PathBuf, String)> {
    let app = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conn-ui/src");
    let markdown = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conn-markdown/src");
    let settings = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conn-settings-ui/src");
    let annotations = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conn-annotations/src");
    let browser = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conn-panel-browser/src");
    let device = Path::new(env!("CARGO_MANIFEST_DIR")).join("../conn-panel-device/src");
    let mut files = Vec::new();
    for root in [app, ui, markdown, settings, annotations, browser, device] {
        collect(&root, &mut files);
    }
    files
        .into_iter()
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !path.components().any(|c| c.as_os_str() == "ui_tests")
                && !name.ends_with("tests.rs")
                && !name.ends_with("shots.rs")
                && name != "badge_bench.rs"
        })
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            // A file's own `#[cfg(test)] mod tests` sits at its end.
            let text = match text.find("#[cfg(test)]\nmod tests") {
                Some(at) => text[..at].to_owned(),
                None => text,
            };
            (path, text)
        })
        .collect()
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
}

/// `path:line` of each line of code in `text` where `hit` says yes; comments are skipped.
fn find(path: &Path, text: &str, hit: impl Fn(&str) -> bool) -> Vec<String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let code = line.trim_start();
            !code.starts_with("//") && hit(code)
        })
        .map(|(n, line)| format!("{}:{}: {}", path.display(), n + 1, line.trim()))
        .collect()
}

#[test]
fn the_guard_reads_the_sources() {
    let files = sources();
    assert!(files.len() > 100, "found {} files", files.len());
    assert!(
        files
            .iter()
            .any(|(path, _)| path.ends_with("sidebar/thread_list.rs")),
        "the sidebar is read"
    );
    for expected in [
        "conn-annotations/src/lib.rs",
        "conn-panel-browser/src/lib.rs",
        "conn-panel-device/src/lib.rs",
    ] {
        assert!(
            files.iter().any(|(path, _)| path.ends_with(expected)),
            "expected extracted crate source {expected} to be scanned"
        );
    }
}

/// A deferred draw is an overlay: it goes through `conn_ui::overlay::deferred`.
#[test]
fn every_deferred_draw_goes_through_the_overlay_wrapper() {
    let mut bypass = Vec::new();
    for (path, text) in sources() {
        if path.ends_with("conn-ui/src/overlay.rs") {
            continue;
        }
        bypass.extend(find(&path, &text, |code| {
            code.match_indices("deferred(").any(|(at, _)| {
                let before = &code[..at];
                !before.ends_with("overlay::")
                    && !before.ends_with("fn ")
                    && !before.ends_with('_')
                    && !before.chars().last().is_some_and(char::is_alphanumeric)
            }) || code.contains("defer_draw(")
        }));
    }
    assert!(
        bypass.is_empty(),
        "these overlays bypass `conn_ui::overlay::deferred`, so the turning glyphs would float \
         over them; use `conn_ui::overlay::deferred(...)`:\n{}",
        bypass.join("\n")
    );
}

/// A tooltip is an overlay: it goes through `ConnTooltipExt`, whose view covers.
#[test]
fn every_tooltip_goes_through_conn_tooltip() {
    let mut bypass = Vec::new();
    let mut chrome = None;
    for (path, text) in sources() {
        if path.ends_with("conn-ui/src/chrome.rs") {
            chrome = Some(text);
            continue;
        }
        bypass.extend(find(&path, &text, |code| {
            code.contains(".tooltip(") || code.contains("hoverable_tooltip(")
        }));
    }
    assert!(
        bypass.is_empty(),
        "these tooltips bypass `ConnTooltipExt`, so the turning glyphs would float over them; \
         use `.conn_tooltip(...)`:\n{}",
        bypass.join("\n")
    );
    let chrome = chrome.expect("conn-ui's chrome.rs");
    assert!(
        chrome.contains("crate::overlay::cover("),
        "the Conn tooltip view must be a `conn_ui::overlay::cover`"
    );
}

/// A root overlay goes in `ConnApp`'s `overlays` list, after the turning host: nothing else is
/// added to the root after the host.
#[test]
fn every_root_overlay_goes_through_the_overlays_list() {
    let render = sources()
        .into_iter()
        .find(|(path, _)| path.ends_with("conn-app/src/app/render.rs"))
        .map(|(_, text)| text)
        .expect("app/render.rs");
    let host = render
        .find("root = root.child(turning.clone());")
        .expect("the root mounts the turning host");
    let rest = &render[host..];
    let end = rest
        .find("\n    }\n")
        .expect("the end of the root's render");
    let after: Vec<&str> = rest[..end]
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .collect();
    assert_eq!(
        after,
        ["root = root.children(overlays);", "root"],
        "only `overlays` may follow the turning host in the root: an overlay added another way \
         draws under nothing yet leaves the turning glyphs' layers over it"
    );
    let before = &render[..host];
    let list = before
        .rfind("let mut overlays")
        .expect("the root collects its overlays");
    assert!(
        !before[list..].contains("root = root") && !before[list..].contains("root.child("),
        "between the overlays list and the turning host, the root takes nothing: an overlay goes \
         in `overlays`"
    );
    assert!(
        before[list..].contains("set_covered(!overlays.is_empty())"),
        "the host is covered while the root draws an overlay"
    );
}
