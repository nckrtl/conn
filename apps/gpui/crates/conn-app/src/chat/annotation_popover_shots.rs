//! Offscreen renders of the Browser's annotation popover with claimed annotations: who holds
//! each one, and its Claim, Release and Complete controls.

use conn_contract::AnnotationStatus;
use conn_contract::support::JsNumber;
use gpui_kit::test::TestWindowExt as _;

use super::card_shots::{bounds_of, open_thread_scene_app, settle};
use super::picker_settings_shots::headless_context;

const WIDTH_PX: f32 = 1300.0;
const HEIGHT_PX: f32 = 760.0;
const THEMES: [(&str, &str); 2] = [("dark-ocean", "dark"), ("t3-code-light", "light")];

fn record(
    id: &str,
    number: i64,
    comment: &str,
    status: AnnotationStatus,
    thread: Option<&str>,
) -> conn_state::AnnotationRecord {
    let mut record: conn_state::AnnotationRecord = conn_contract::from_json(serde_json::json!({
        "id": id, "comment": comment, "source": "browser",
        "url": "http://localhost:3000/settings", "pathname": "/settings", "element": "button",
        "projectId": "proj-parity", "number": 1, "revision": 1, "status": "todo",
        "hasScreenshot": false, "createdAt": "2026-12-11T12:00:00Z",
    }))
    .unwrap_or_else(|error| panic!("no record: {error}"));
    record.number = JsNumber(number as f64);
    record.status = status;
    record.claimed_by_thread_id = thread.map(str::to_owned);
    record
}

/// Renders the popover in dark and light with a waiting, a claimed, an orphaned and a done
/// annotation.
///
/// `CONN_ANNOTATION_SHOTS_DIR=<dir> cargo test -p conn-app
/// render_annotation_popover_claim_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_ANNOTATION_SHOTS_DIR"]
fn render_annotation_popover_claim_screenshots() {
    let Some(dir) = std::env::var_os("CONN_ANNOTATION_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("no shots dir: {error}"));
    for (theme, name) in THEMES {
        let mut ctx = headless_context();
        let (window, _, app) = open_thread_scene_app(
            &mut ctx,
            theme,
            WIDTH_PX,
            HEIGHT_PX,
            conn_state::ThreadState::new("thread-selected"),
            |_| {},
        );
        ctx.update(|cx| {
            app.update(cx, |app, cx| {
                app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
            });
        });
        settle(&mut ctx, window);
        // No server runs here, so the panel gets a ready project list directly, with the
        // title of the thread that holds `held`.
        ctx.update(|cx| {
            let panel = app.read(cx).right_panel_for_test().clone();
            panel.update(cx, |panel, cx| {
                panel.set_annotations(
                    vec![
                        record(
                            "wait",
                            8,
                            "Make the save button blue",
                            AnnotationStatus::Todo,
                            None,
                        ),
                        record(
                            "held",
                            12,
                            "Tighten the header padding",
                            AnnotationStatus::InProgress,
                            Some("thread-pinned"),
                        ),
                        record(
                            "lost",
                            14,
                            "Align the footer links",
                            AnnotationStatus::InProgress,
                            Some("thread-deleted"),
                        ),
                        record("done", 3, "Rename the tab", AnnotationStatus::Done, None),
                    ],
                    conn_state::ClaimerTitles::from([(
                        "thread-pinned".to_owned(),
                        "Pinned active thread".to_owned(),
                    )]),
                    true,
                    cx,
                );
            });
        });
        settle(&mut ctx, window);
        ctx.update_window(window, |_, w, c| {
            w.click("browser-annotations-queue", c);
        })
        .unwrap_or_else(|error| panic!("no click: {error}"));
        settle(&mut ctx, window);
        let popover = bounds_of(&mut ctx, window, "Annotations queue");
        let image = ctx
            .capture_screenshot(window)
            .unwrap_or_else(|error| panic!("no screenshot: {error}"));
        let scale = image.width() as f32 / WIDTH_PX;
        let dev = |points: f32| (points * scale).round().max(0.0) as u32;
        let left = dev(f32::from(popover.left()) - 16.0);
        let top = dev(f32::from(popover.top()) - 16.0);
        let width = dev(f32::from(popover.size.width) + 32.0).min(image.width() - left);
        let height = dev(f32::from(popover.size.height) + 32.0).min(image.height() - top);
        image::imageops::crop_imm(&image, left, top, width, height)
            .to_image()
            .save(dir.join(format!("annotation-popover-{name}.png")))
            .unwrap_or_else(|error| panic!("no PNG: {error}"));
    }
}
