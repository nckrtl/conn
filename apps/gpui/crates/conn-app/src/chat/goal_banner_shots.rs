//! Offscreen renders and pixel checks of the `/goal` strip above the composer, in dark and light.

use std::path::Path;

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
/// A pixel is ink when it differs from the strip's fill by more than this on some channel.
const INK_THRESHOLD: i32 = 40;

/// The goal rows each scene sets: `(name, provider, goal)`.
fn scenes() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "claude-active",
            "claudeAgent",
            json!({"status": "active", "objective": "Make every test in the suite pass", "checks": 2,
                   "lastCheck": "Two tests in conn-state still fail: shell_sequence and goal_row."}),
        ),
        (
            "codex-paused",
            "codex",
            json!({"status": "paused", "objective": "Port the sidebar search to conn-state",
                   "tokensUsed": 48_200, "timeUsedSeconds": 312}),
        ),
        (
            "claude-met",
            "claudeAgent",
            json!({"status": "complete", "objective": "Make every test in the suite pass", "checks": 4}),
        ),
    ]
}

/// The kitchen-sink thread in `theme_id` with `goal` on `provider`, drawn offscreen.
fn open_goal_scene(
    ctx: &mut HeadlessAppContext,
    theme_id: &str,
    provider: &str,
    goal: Value,
) -> AnyWindowHandle {
    let mut thread = conn_state::ThreadState::new(THREAD);
    thread.synchronized = true;
    let (window, _) = open_thread_scene_with(ctx, theme_id, WIDTH_PX, HEIGHT_PX, thread, |shell| {
        let row = shell
            .threads
            .iter_mut()
            .find(|t| t.id == THREAD)
            .unwrap_or_else(|| panic!("no kitchen-sink thread"));
        row.provider_instance_id = provider.to_owned();
        row.goal = Some(
            conn_contract::from_json(goal).unwrap_or_else(|error| panic!("bad goal row: {error}")),
        );
    });
    settle(ctx, window);
    window
}

/// The strip's bounds: the status element labelled with its full description.
fn strip_bounds(ctx: &mut HeadlessAppContext, window: AnyWindowHandle) -> Bounds<Pixels> {
    ctx.update_window(window, |_, w, _| {
        // The strip reads `Goal <status>. <objective>`; a sidebar badge `Goal set: <title>`.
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
            .unwrap_or_else(|| panic!("no goal strip"))
    })
    .unwrap_or_else(|error| panic!("no window: {error}"))
}

/// Columns of ink in the strip's text area, sampled on its vertical middle band.
fn ink_columns(image: &RgbaImage, scale: f32, strip: Bounds<Pixels>) -> usize {
    let dev = |points: f32| (points * scale).round() as u32;
    let fill = image.get_pixel(
        dev(f32::from(strip.left()) + 4.0),
        dev(f32::from(strip.top()) + 3.0),
    );
    let (left, right) = (
        dev(f32::from(strip.left()) + 30.0),
        dev(f32::from(strip.right()) - 80.0),
    );
    let (top, bottom) = (
        dev(f32::from(strip.top()) + 4.0),
        dev(f32::from(strip.bottom()) - 4.0),
    );
    (left..right)
        .filter(|&x| {
            (top..bottom).any(|y| {
                let p = image.get_pixel(x, y);
                (0..3).any(|c| (i32::from(p[c]) - i32::from(fill[c])).abs() > INK_THRESHOLD)
            })
        })
        .count()
}

/// The strip sits inside the chat lane, right above the composer, with legible text on its own
/// fill, in dark and light, for each goal shape.
#[test]
fn the_goal_strip_sits_above_the_composer_with_legible_text() {
    let mut ctx = headless_context();
    for (theme_id, theme) in THEMES {
        for (name, provider, goal) in scenes() {
            let window = open_goal_scene(&mut ctx, theme_id, provider, goal);
            let strip = strip_bounds(&mut ctx, window);
            let composer = bounds_of(&mut ctx, window, "Message input card");
            let gap = f32::from(composer.top()) - f32::from(strip.bottom());
            assert!(
                (0.0..=12.0).contains(&gap),
                "{theme} {name}: the strip ends {gap}pt above the composer"
            );
            assert!(
                strip.left() >= composer.left() - gpui_kit::px(1.0)
                    && strip.right() <= composer.right() + gpui_kit::px(1.0),
                "{theme} {name}: the strip leaves the chat lane"
            );
            let image = ctx
                .capture_screenshot(window)
                .unwrap_or_else(|error| panic!("no screenshot: {error}"));
            let scale = image.width() as f32 / WIDTH_PX;
            let ink = ink_columns(&image, scale, strip);
            assert!(
                ink as f32 > 60.0 * scale,
                "{theme} {name}: only {ink} columns of text ink in the strip"
            );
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
        for (name, provider, goal) in scenes() {
            let window = open_goal_scene(&mut ctx, theme_id, provider, goal);
            let strip = strip_bounds(&mut ctx, window);
            let composer = bounds_of(&mut ctx, window, "Message input card");
            let image = ctx
                .capture_screenshot(window)
                .unwrap_or_else(|error| panic!("no screenshot: {error}"));
            let scale = image.width() as f32 / WIDTH_PX;
            let dev = |points: f32| (points * scale).round().max(0.0) as u32;
            let top = dev(f32::from(strip.top()) - 24.0);
            let bottom = dev(f32::from(composer.bottom()) + 12.0).min(image.height());
            let left = dev(f32::from(composer.left()) - 24.0);
            let right = dev(f32::from(composer.right()) + 24.0).min(image.width());
            image::imageops::crop_imm(&image, left, top, right - left, bottom - top)
                .to_image()
                .save(dir.join(format!("{prefix}-{theme}-{name}.png")))
                .unwrap_or_else(|error| panic!("no PNG: {error}"));
        }
    }
}

/// The strip against a live `conn-server`: mounts the app offscreen on `CONN_GOAL_LIVE_SERVER`
/// with the bearer in `CONN_GOAL_LIVE_TOKEN_FILE`, opens `CONN_GOAL_LIVE_THREAD`, waits for its
/// goal strip and saves `<CONN_GOAL_SHOTS_DIR>/live-<theme>-<CONN_GOAL_LIVE_NAME>.png`. It opens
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
                "no goal strip for {thread_id} (thread seen: {selected})"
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
        // what the strip shows once the server answers.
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
