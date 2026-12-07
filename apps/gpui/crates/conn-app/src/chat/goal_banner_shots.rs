//! Offscreen renders and pixel checks of the `/goal` tray under the composer card, in dark and
//! light.

use std::path::Path;

use conn_theme::{Rgba, Tokens};
use gpui_kit::test::TestQueryExt as _;
use gpui_kit::{AnyWindowHandle, Bounds, HeadlessAppContext, Pixels};
use image::RgbaImage;
use serde_json::{Value, json};

use super::card_shots::{bounds_of, open_thread_scene_with, settle};
use super::picker_settings_shots::headless_context;

const WIDTH_PX: f32 = 1100.0;
const HEIGHT_PX: f32 = 720.0;
const THEMES: [(&str, &str); 2] = [("dark-ocean", "dark"), ("t3-code-light", "light")];
const THREAD: &str = "thread-selected";
/// A pixel is ink when it differs from the tray's fill by more than this on some channel.
const INK_THRESHOLD: i32 = 40;
/// The tray's top runs this far behind the card.
const TUCK_PX: f32 = 16.0;
/// The tray's sides sit this far inside the card's.
const INSET_PX: f32 = 20.0;
/// The whole tray: the tucked top less its missing top border, one 34px row, the bottom border.
const TRAY_HEIGHT_PX: f32 = 15.0 + 34.0 + 1.0;

/// The goal rows each scene sets: `(name, provider, thread status, goal)`.
fn scenes() -> Vec<(&'static str, &'static str, &'static str, Value)> {
    vec![
        (
            "claude-active",
            "claudeAgent",
            "completed",
            json!({"status": "active", "objective": "Make every test in the suite pass", "checks": 2,
                   "lastCheck": "Two tests in conn-state still fail: shell_sequence and goal_row."}),
        ),
        (
            "claude-checking",
            "claudeAgent",
            "running",
            json!({"status": "active", "objective": "Make every test in the suite pass", "checks": 3}),
        ),
        (
            "codex-active",
            "codex",
            "completed",
            json!({"status": "active", "objective": "Port the sidebar search to conn-state",
                   "tokensUsed": 12_400, "tokenBudget": 50_000, "timeUsedSeconds": 185}),
        ),
        (
            "codex-paused",
            "codex",
            "completed",
            json!({"status": "paused", "objective": "Port the sidebar search to conn-state",
                   "tokensUsed": 48_200, "timeUsedSeconds": 312}),
        ),
        (
            "codex-blocked",
            "codex",
            "completed",
            json!({"status": "blocked", "objective": "Port the sidebar search to conn-state",
                   "tokensUsed": 48_200, "timeUsedSeconds": 312}),
        ),
        (
            "claude-met",
            "claudeAgent",
            "completed",
            json!({"status": "complete", "objective": "Make every test in the suite pass", "checks": 4}),
        ),
    ]
}

/// The kitchen-sink thread in `theme_id` with `goal` on `provider`, drawn offscreen.
fn open_goal_scene(
    ctx: &mut HeadlessAppContext,
    theme_id: &str,
    provider: &str,
    thread_status: &str,
    goal: Value,
) -> (AnyWindowHandle, Tokens) {
    let mut thread = conn_state::ThreadState::new(THREAD);
    thread.synchronized = true;
    let status: conn_contract::OrchestrationV2ShellThreadStatus =
        conn_contract::from_json(json!(thread_status))
            .unwrap_or_else(|error| panic!("bad thread status: {error}"));
    let (window, tokens) =
        open_thread_scene_with(ctx, theme_id, WIDTH_PX, HEIGHT_PX, thread, |shell| {
            let row = shell
                .threads
                .iter_mut()
                .find(|t| t.id == THREAD)
                .unwrap_or_else(|| panic!("no kitchen-sink thread"));
            row.provider_instance_id = provider.to_owned();
            row.status = status;
            row.goal = Some(
                conn_contract::from_json(goal)
                    .unwrap_or_else(|error| panic!("bad goal row: {error}")),
            );
        });
    settle(ctx, window);
    (window, tokens)
}

/// The tray's bounds: the status element labelled with its full description.
fn strip_bounds(ctx: &mut HeadlessAppContext, window: AnyWindowHandle) -> Bounds<Pixels> {
    ctx.update_window(window, |_, w, _| {
        // The tray reads `Goal <status>. <objective>`; a sidebar badge `Goal set: <title>`.
        w.elements()
            .iter()
            .find(|element| {
                element.label().is_some_and(|l| {
                    l.strip_prefix("Goal ")
                        .and_then(|rest| rest.split_once(". "))
                        .is_some_and(|(status, _)| !status.contains(':'))
                })
            })
            .map(|element| element.bounds())
            .unwrap_or_else(|| panic!("no goal tray"))
    })
    .unwrap_or_else(|error| panic!("no window: {error}"))
}

/// The largest channel difference between a pixel and `color`.
fn distance(pixel: &image::Rgba<u8>, color: Rgba) -> i32 {
    let want = [color.r, color.g, color.b].map(|c| (c * 255.0).round() as i32);
    (0..3)
        .map(|c| (i32::from(pixel[c]) - want[c]).abs())
        .max()
        .unwrap_or(0)
}

/// Columns of ink in the tray's visible band, between its glyph and its buttons.
fn ink_columns(image: &RgbaImage, scale: f32, tray: Bounds<Pixels>, card_bottom: f32) -> usize {
    let dev = |points: f32| (points * scale).round() as u32;
    let fill = *image.get_pixel(dev(f32::from(tray.left()) + 4.0), dev(card_bottom + 3.0));
    let (left, right) = (
        dev(f32::from(tray.left()) + 30.0),
        dev(f32::from(tray.right()) - 90.0),
    );
    let (top, bottom) = (dev(card_bottom + 4.0), dev(f32::from(tray.bottom()) - 4.0));
    (left..right)
        .filter(|&x| {
            (top..bottom).any(|y| {
                let p = image.get_pixel(x, y);
                (0..3).any(|c| (i32::from(p[c]) - i32::from(fill[c])).abs() > INK_THRESHOLD)
            })
        })
        .count()
}

/// The tray tucks under the card: 20px in from its sides, its top 16px behind the card (which
/// paints over it), one 34px line below, filled like the queue tray, with legible text, in dark
/// and light, for each goal shape. An active or checking goal's glyph is the goal pink.
#[test]
fn the_goal_tray_tucks_under_the_composer_on_one_line() {
    let mut ctx = headless_context();
    for (theme_id, theme) in THEMES {
        for (name, provider, thread_status, goal) in scenes() {
            let (window, tokens) =
                open_goal_scene(&mut ctx, theme_id, provider, thread_status, goal);
            let tray = strip_bounds(&mut ctx, window);
            let card = bounds_of(&mut ctx, window, "Message input card");
            let (tray_left, tray_right) = (f32::from(tray.left()), f32::from(tray.right()));
            let (tray_top, tray_bottom) = (f32::from(tray.top()), f32::from(tray.bottom()));
            let (card_left, card_right) = (f32::from(card.left()), f32::from(card.right()));
            let card_bottom = f32::from(card.bottom());
            let near = |a: f32, b: f32| (a - b).abs() <= 1.0;
            assert!(
                near(tray_left, card_left + INSET_PX) && near(tray_right, card_right - INSET_PX),
                "{theme} {name}: the tray is inset {INSET_PX}px: {tray:?} in {card:?}"
            );
            assert!(
                near(tray_top, card_bottom - TUCK_PX),
                "{theme} {name}: the tray's top is {TUCK_PX}px behind the card: {tray_top} vs {card_bottom}"
            );
            assert!(
                near(tray_bottom - tray_top, TRAY_HEIGHT_PX),
                "{theme} {name}: one line only: the tray is {}px tall",
                tray_bottom - tray_top
            );
            let image = ctx
                .capture_screenshot(window)
                .unwrap_or_else(|error| panic!("no screenshot: {error}"));
            let scale = image.width() as f32 / WIDTH_PX;
            let px_at = |x: f32, y: f32| {
                *image.get_pixel((x * scale).round() as u32, (y * scale).round() as u32)
            };
            let tray_fill = super::queue_tray::tray_fill(&tokens);
            let card_fill = super::composer::composer_fill(&tokens);
            // Below the card: the tray's own fill, under the card's soft shadow (as in the lab).
            let below = px_at(tray_left + 4.0, card_bottom + 3.0);
            assert!(
                distance(&below, tray_fill) <= 8
                    && distance(&below, tray_fill) < distance(&below, card_fill),
                "{theme} {name}: the tray is filled like the queue tray: {below:?} vs {tray_fill:?}"
            );
            // Its tucked top: the card paints over it.
            let tucked = px_at(tray_left + 4.0, card_bottom - 6.0);
            assert!(
                distance(&tucked, card_fill) < distance(&tucked, tray_fill)
                    || distance(&tucked, card_fill) <= 3,
                "{theme} {name}: the card covers the tray's top: {tucked:?}"
            );
            // Beside the tray, under the card's corner: no tray.
            let beside = px_at(card_left + INSET_PX / 2.0, card_bottom + 8.0);
            assert!(
                distance(&beside, tray_fill) > 1,
                "{theme} {name}: nothing of the tray shows beside it: {beside:?}"
            );
            let ink = ink_columns(&image, scale, tray, card_bottom);
            assert!(
                ink as f32 > 60.0 * scale,
                "{theme} {name}: only {ink} columns of text ink in the tray"
            );
            if matches!(name, "claude-active" | "claude-checking" | "codex-active") {
                // The 14px glyph sits 12px in from the border, centred on the visible line.
                let (x0, y0) = (tray_left + 1.0 + 12.0, tray_bottom - 1.0 - 17.0 - 7.0);
                let pink = (0..28)
                    .flat_map(|dx| (0..28).map(move |dy| (dx, dy)))
                    .map(|(dx, dy)| px_at(x0 + dx as f32 / 2.0, y0 + dy as f32 / 2.0))
                    .filter(|p| distance(p, tokens.goal) <= 40)
                    .count();
                assert!(
                    pink > 6,
                    "{theme} {name}: the glyph is goal pink ({pink} px)"
                );
            }
        }
    }
}

/// Pixels of the window that changed between `before` and `after`, outside `keep_out` (grown by
/// 2pt), where the pointer's own hover fills draw.
fn changed_outside(
    before: &RgbaImage,
    after: &RgbaImage,
    scale: f32,
    keep_out: Bounds<Pixels>,
) -> usize {
    let dev = |points: f32| (points * scale).round() as i64;
    let (l, r) = (
        dev(f32::from(keep_out.left()) - 2.0),
        dev(f32::from(keep_out.right()) + 2.0),
    );
    let (t, b) = (
        dev(f32::from(keep_out.top()) - 2.0),
        dev(f32::from(keep_out.bottom()) + 2.0),
    );
    before
        .enumerate_pixels()
        .filter(|(x, y, p)| {
            let (x, y) = (i64::from(*x), i64::from(*y));
            let inside = (l..r).contains(&x) && (t..b).contains(&y);
            !inside && *p != after.get_pixel(x as u32, y as u32)
        })
        .count()
}

/// The screen after the pointer rests on the element labelled `label` past a tooltip's delay.
fn rest_on(ctx: &mut HeadlessAppContext, window: AnyWindowHandle, label: &str) -> RgbaImage {
    let at = bounds_of(ctx, window, label).center();
    super::card_shots::hover(ctx, window, at);
    ctx.advance_clock(std::time::Duration::from_secs(3));
    settle(ctx, window);
    ctx.capture_screenshot(window)
        .unwrap_or_else(|error| panic!("no screenshot: {error}"))
}

/// Resting on the objective shows nothing outside the tray: no last-check reason on hover
/// (Nick, 2026-12-06). Resting on Edit does show its tooltip there, so the check would see one.
#[test]
fn hovering_the_objective_shows_no_last_check_reason() {
    let mut ctx = headless_context();
    for (theme_id, theme) in THEMES {
        let (name, provider, thread_status, goal) = scenes()
            .into_iter()
            .find(|(name, ..)| *name == "claude-active")
            .unwrap_or_else(|| panic!("no claude-active scene"));
        assert!(goal["lastCheck"].is_string(), "the scene has a last check");
        let (window, _) = open_goal_scene(&mut ctx, theme_id, provider, thread_status, goal);
        let tray = strip_bounds(&mut ctx, window);
        let before = ctx
            .capture_screenshot(window)
            .unwrap_or_else(|error| panic!("no screenshot: {error}"));
        let scale = before.width() as f32 / WIDTH_PX;
        let label = ctx
            .update_window(window, |_, w, _| {
                w.elements()
                    .iter()
                    .filter_map(|e| e.label().map(|l| l.to_string()))
                    .find(|l| l.starts_with("Goal active. "))
            })
            .unwrap_or_else(|error| panic!("no window: {error}"))
            .unwrap_or_else(|| panic!("{theme} {name}: no tray label"));
        assert!(!label.contains("Last check"), "{theme} {name}: {label}");

        let objective = rest_on(&mut ctx, window, &label);
        let changed = changed_outside(&before, &objective, scale, tray);
        assert_eq!(
            changed, 0,
            "{theme} {name}: resting on the objective drew {changed} pixels outside the tray"
        );
        let edit = rest_on(&mut ctx, window, "Edit goal");
        let changed = changed_outside(&before, &edit, scale, tray);
        assert!(
            changed > 100,
            "{theme} {name}: Edit's tooltip shows outside the tray ({changed} pixels)"
        );
    }
}

/// The queue pile (#673: an annotation and a message) above the card and the goal tray under it
/// share the composer lane: the pile tucks behind the card's top, the tray behind its bottom.
#[test]
fn the_pile_and_the_goal_tray_share_the_composer_lane() {
    use crate::ui_tests::annotation_queue::{Queued, queued_thread};
    let mut ctx = headless_context();
    for (theme_id, theme) in THEMES {
        let mut thread = queued_thread(
            THREAD,
            true,
            &[
                Queued::Annotation("ann-4", 4, "Rename the gray button for typing"),
                Queued::Message("Then apply the styles quickly"),
            ],
        );
        thread.synchronized = true;
        let (window, _) =
            open_thread_scene_with(&mut ctx, theme_id, WIDTH_PX, HEIGHT_PX, thread, |shell| {
                let row = shell
                    .threads
                    .iter_mut()
                    .find(|t| t.id == THREAD)
                    .unwrap_or_else(|| panic!("no kitchen-sink thread"));
                row.provider_instance_id = "claudeAgent".to_owned();
                row.goal = Some(
                    conn_contract::from_json(json!({
                        "status": "active", "objective": "Make every test in the suite pass",
                        "checks": 1
                    }))
                    .unwrap_or_else(|error| panic!("bad goal row: {error}")),
                );
            });
        settle(&mut ctx, window);
        let card = bounds_of(&mut ctx, window, "Message input card");
        let annotation = bounds_of(
            &mut ctx,
            window,
            "Annotation 1 of 2: Rename the gray button for typing",
        );
        let tray = strip_bounds(&mut ctx, window);
        assert!(
            annotation.bottom() <= card.top() + gpui_kit::px(1.0)
                && annotation.bottom() > card.top() - gpui_kit::px(40.0),
            "{theme}: the pile's first row sits on the card: {annotation:?} over {card:?}"
        );
        assert!(
            (f32::from(tray.top()) - (f32::from(card.bottom()) - TUCK_PX)).abs() <= 1.0,
            "{theme}: the tray tucks under the card: {tray:?} under {card:?}"
        );
        if let Some(dir) = std::env::var_os("CONN_GOAL_SHOTS_DIR") {
            let image = ctx
                .capture_screenshot(window)
                .unwrap_or_else(|error| panic!("no screenshot: {error}"));
            let scale = image.width() as f32 / WIDTH_PX;
            let dev = |points: f32| (points * scale).round().max(0.0) as u32;
            let top = dev(f32::from(annotation.top()) - 40.0);
            let bottom = dev(f32::from(tray.bottom()) + 12.0).min(image.height());
            let left = dev(f32::from(card.left()) - 24.0);
            let right = dev(f32::from(card.right()) + 24.0).min(image.width());
            image::imageops::crop_imm(&image, left, top, right - left, bottom - top)
                .to_image()
                .save(Path::new(&dir).join(format!("pile-and-tray-{theme}.png")))
                .unwrap_or_else(|error| panic!("no PNG: {error}"));
        }
    }
}

/// Renders each goal scene in dark and light to `<dir>/<prefix>-<theme>-<scene>.png`.
///
/// `CONN_GOAL_SHOTS_DIR=<dir> CONN_GOAL_SHOTS_PREFIX=after cargo test -p conn-app
/// render_goal_banner_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_GOAL_SHOTS_DIR"]
fn render_goal_banner_screenshots() {
    let Some(dir) = std::env::var_os("CONN_GOAL_SHOTS_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap_or_else(|error| panic!("no output folder: {error}"));
    let prefix = std::env::var("CONN_GOAL_SHOTS_PREFIX").unwrap_or_else(|_| "after".to_owned());
    let mut ctx = headless_context();
    for (theme_id, theme) in THEMES {
        for (name, provider, thread_status, goal) in scenes() {
            let (window, _) = open_goal_scene(&mut ctx, theme_id, provider, thread_status, goal);
            save_tray_shot(
                &mut ctx,
                window,
                &dir.join(format!("{prefix}-{theme}-{name}.png")),
            );
            // The checking goal, edited in place.
            if name == "claude-checking" {
                ctx.update_window(window, |_, w, cx| {
                    use gpui_kit::test::TestWindowExt as _;
                    w.render_frame(cx);
                    w.click("chat-goal-banner-edit", cx);
                })
                .unwrap_or_else(|error| panic!("no window: {error}"));
                settle(&mut ctx, window);
                save_tray_shot(
                    &mut ctx,
                    window,
                    &dir.join(format!("{prefix}-{theme}-editing.png")),
                );
            }
        }
    }
}

/// Saves the composer card and its tray, cropped, to `path`.
fn save_tray_shot(ctx: &mut HeadlessAppContext, window: AnyWindowHandle, path: &Path) {
    let strip = strip_bounds(ctx, window);
    let composer = bounds_of(ctx, window, "Message input card");
    let image = ctx
        .capture_screenshot(window)
        .unwrap_or_else(|error| panic!("no screenshot: {error}"));
    let scale = image.width() as f32 / WIDTH_PX;
    let dev = |points: f32| (points * scale).round().max(0.0) as u32;
    let top = dev(f32::from(composer.top()) - 24.0);
    let bottom = dev(f32::from(strip.bottom()) + 12.0).min(image.height());
    let left = dev(f32::from(composer.left()) - 24.0);
    let right = dev(f32::from(composer.right()) + 24.0).min(image.width());
    image::imageops::crop_imm(&image, left, top, right - left, bottom - top)
        .to_image()
        .save(path)
        .unwrap_or_else(|error| panic!("no PNG: {error}"));
}

/// The tray against a live `conn-server`: mounts the app offscreen on `CONN_GOAL_LIVE_SERVER`
/// with the bearer in `CONN_GOAL_LIVE_TOKEN_FILE`, opens `CONN_GOAL_LIVE_THREAD`, waits for its
/// goal tray and saves `<CONN_GOAL_SHOTS_DIR>/live-<theme>-<CONN_GOAL_LIVE_NAME>.png`. It opens
/// no window on screen and takes no focus.
#[test]
#[ignore = "needs a live conn-server; set CONN_GOAL_LIVE_SERVER"]
fn render_live_goal_banner() {
    use gpui_kit::{AppContext as _, Point, WindowBounds, WindowOptions, px, size};

    let (Ok(server), Ok(token_file), Ok(thread_id), Some(dir)) = (
        std::env::var("CONN_GOAL_LIVE_SERVER"),
        std::env::var("CONN_GOAL_LIVE_TOKEN_FILE"),
        std::env::var("CONN_GOAL_LIVE_THREAD"),
        std::env::var_os("CONN_GOAL_SHOTS_DIR"),
    ) else {
        return;
    };
    let name = std::env::var("CONN_GOAL_LIVE_NAME").unwrap_or_else(|_| "goal".to_owned());
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap_or_else(|error| panic!("no output folder: {error}"));
    let token = std::fs::read_to_string(&token_file)
        .unwrap_or_else(|error| panic!("no token: {error}"))
        .trim()
        .to_owned();
    let mut ctx = headless_context();
    for (theme_id, theme) in THEMES {
        let theme_def = conn_theme::theme_by_id(theme_id)
            .unwrap_or_else(|| panic!("{theme_id} is not a built-in theme"));
        let tokens = conn_theme::Tokens::derive(&theme_def);
        let startup = crate::live::StartupServer {
            config: conn_client::ServerConfig {
                http_base_url: url::Url::parse(&server)
                    .unwrap_or_else(|error| panic!("bad server url: {error}")),
                credential: conn_client::Credential::Bearer(token.clone()),
            },
            label: None,
            orbit_server_id: None,
        };
        let (window, app) = ctx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::register(cx);
            crate::theme::apply_kit_theme(&tokens, cx);
            crate::app::register_keybindings(cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(gpui_kit::Bounds::new(
                        Point::default(),
                        size(px(WIDTH_PX), px(HEIGHT_PX)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                {
                    let tokens = tokens.clone();
                    move |window, cx| {
                        cx.new(|cx| {
                            crate::app::ConnApp::new(
                                theme_def.id,
                                tokens,
                                Some(startup),
                                window,
                                cx,
                            )
                        })
                    }
                },
            )
            .unwrap_or_else(|error| panic!("no window: {error}"))
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut selected = false;
        loop {
            settle(&mut ctx, window);
            let ready = ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    if !selected && app.shell().find_thread(&thread_id).is_some() {
                        app.select_thread(thread_id.clone(), cx);
                        selected = true;
                    }
                    selected
                        && app
                            .chat_for_test()
                            .read(cx)
                            .goal_banner_for_test()
                            .is_some()
                })
            });
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no goal tray for {thread_id} (thread seen: {selected})"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        settle(&mut ctx, window);
        let label = ctx.update(|cx| {
            app.read(cx)
                .chat_for_test()
                .read(cx)
                .goal_banner_for_test()
                .map(|b| b.a11y_label())
        });
        println!("{theme}: {label:?}");
        let image = ctx
            .capture_screenshot(window)
            .unwrap_or_else(|error| panic!("no screenshot: {error}"));
        image
            .save(dir.join(format!("live-{theme}-{name}.png")))
            .unwrap_or_else(|error| panic!("no PNG: {error}"));
        // `CONN_GOAL_LIVE_CLEAR=1`: press Clear on an unsettled goal (first theme only) and save
        // what the tray shows once the server answers.
        let unsettled = ctx.update(|cx| {
            app.read(cx)
                .chat_for_test()
                .read(cx)
                .goal_banner_for_test()
                .is_some_and(|b| !b.status.settled())
        });
        if std::env::var("CONN_GOAL_LIVE_CLEAR").as_deref() == Ok("1") && unsettled {
            ctx.update_window(window, |_, w, cx| {
                use gpui_kit::test::TestWindowExt as _;
                w.render_frame(cx);
                w.click("chat-goal-banner-clear", cx);
            })
            .unwrap_or_else(|error| panic!("no window: {error}"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                settle(&mut ctx, window);
                let status = ctx.update(|cx| {
                    app.read(cx)
                        .chat_for_test()
                        .read(cx)
                        .goal_banner_for_test()
                        .map(|b| b.status)
                });
                if status.is_none_or(super::goal_banner::GoalStatus::settled) {
                    println!("{theme} after Clear: {status:?}");
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "Clear never settled the goal: {status:?}"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let image = ctx
                .capture_screenshot(window)
                .unwrap_or_else(|error| panic!("no screenshot: {error}"));
            image
                .save(dir.join(format!("live-{theme}-{name}-cleared.png")))
                .unwrap_or_else(|error| panic!("no PNG: {error}"));
            return;
        }
    }
}
