//! What a working thread costs while it sits on screen: how many frames a second the window
//! draws, which views each frame rebuilds, and how long that takes, with the real text system.
//!
//! The headless platform has no display link, so [`run_display`] plays one: each 120 Hz vsync it
//! moves the clock on (timers fire), runs the next-frame callbacks (as the display link does),
//! and the test platform draws whatever is dirty. A vsync counts as a frame when the root view
//! rendered in it. The vsyncs keep to the wall clock too, because some animations do: the
//! scrollbars fade on `Instant::now`, and asking for a frame each vsync while they run.

use std::time::{Duration, Instant};

use conn_state::{ShellState, ThreadState};
use conn_theme::Tokens;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, HeadlessAppContext, Point, WindowBounds,
    WindowOptions, px, size,
};

use super::{ThreadSeedSpec, kitchen_sink_shell, kitchen_sink_thread, make_thread_shell};
use crate::app::{ConnApp, register_keybindings};
use crate::render_stats::{self, RenderCounts};

/// One vsync of a 120 Hz (ProMotion) display.
const VSYNC: Duration = Duration::from_nanos(8_333_333);
const VSYNCS_PER_SECOND: u32 = 120;
/// The thread on screen, working.
const WORKING: &str = "thread-working-bg";

/// The kitchen-sink shell plus `extra` active threads, so the sidebar has real work to do.
fn busy_shell(extra: usize) -> ShellState {
    let base = kitchen_sink_shell();
    let ids: Vec<(String, String)> = (0..extra)
        .map(|n| {
            (
                format!("thread-extra-{n}"),
                format!("Background thread number {n}"),
            )
        })
        .collect();
    let mut threads = base.threads.clone();
    threads.extend(ids.iter().map(|(id, title)| {
        make_thread_shell(ThreadSeedSpec {
            id,
            project_id: "proj-parity",
            title,
            status: "completed",
            activity_run_status: None,
            pinned_at: None,
            settled_at: None,
            pending_kind: None,
        })
    }));
    ShellState::from_parts(base.projects, threads, Vec::new(), Some(100))
}

/// The kitchen-sink timeline, on [`WORKING`] and with a turn running: the Working row shimmers.
fn working_thread() -> ThreadState {
    let mut thread = kitchen_sink_thread();
    thread.thread_id = WORKING.to_owned();
    thread.working = true;
    thread
}

/// A 1440×900 `ConnApp` window on the headless platform with Core Text shaping, showing a
/// working thread next to a sidebar of `extra` + 6 threads.
fn mount_working(extra: usize) -> (HeadlessAppContext, AnyWindowHandle, Entity<ConnApp>) {
    mount_working_in("dark-ocean", extra)
}

/// [`mount_working`] in the theme `theme_id`.
fn mount_working_in(
    theme_id: &str,
    extra: usize,
) -> (HeadlessAppContext, AnyWindowHandle, Entity<ConnApp>) {
    mount_thread_in(theme_id, busy_shell(extra), working_thread())
}

pub(super) fn mount_thread_in(
    theme_id: &str,
    shell: ShellState,
    mut thread: ThreadState,
) -> (HeadlessAppContext, AnyWindowHandle, Entity<ConnApp>) {
    // A loaded timeline keeps its loading spinner out of the frame measurements.
    thread.synchronized = true;
    // `current_platform(true)` needs the main thread, which libtest does not give a test.
    let mut ctx = HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(crate::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
    let tokens = Tokens::derive(&theme);
    let (window, app) = ctx.update(|cx| {
        gpui_kit::init(cx);
        crate::fonts::register(cx);
        crate::theme::apply_kit_theme(&tokens, cx);
        register_keybindings(cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(1440.0), px(900.0)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            cx,
            |window, cx| {
                let tokens = tokens.clone();
                cx.new(|cx| ConnApp::new(theme.id, tokens, None, window, cx))
            },
        )
        .expect("a window")
    });
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_thread_for_test(thread.thread_id.clone(), thread, cx);
        });
    });
    ctx.run_until_parked();
    // Let the first frames settle: images, layout passes, and the scrollbars shown at mount,
    // which ask for a frame every vsync until they have faded (about 2.5 s).
    run_display(&mut ctx, window, 4 * VSYNCS_PER_SECOND);
    (ctx, window, app)
}

/// What `vsyncs` vsyncs of a 120 Hz display drew.
#[derive(Debug)]
struct Drawn {
    vsyncs: u32,
    /// Vsyncs in which the window drew a frame.
    frames: u32,
    renders: RenderCounts,
    /// Wall time spent in the vsyncs: drawing, plus the timers and tasks they ran.
    busy: Duration,
}

impl Drawn {
    fn per_second(&self, count: u64) -> f64 {
        count as f64 * f64::from(VSYNCS_PER_SECOND) / f64::from(self.vsyncs)
    }
}

impl std::fmt::Display for Drawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = f64::from(self.vsyncs) / f64::from(VSYNCS_PER_SECOND);
        let busy_ms_per_s = self.busy.as_secs_f64() * 1000.0 / seconds;
        write!(
            f,
            "{:.1} frames/s; renders/s: root {:.1}, sidebar {:.1}, header {:.1}, chat {:.1}, \
             right panel {:.1}; {busy_ms_per_s:.0} ms busy per second ({:.1}% of one core), \
             {:.2} ms per frame",
            self.per_second(u64::from(self.frames)),
            self.per_second(self.renders.root),
            self.per_second(self.renders.sidebar),
            self.per_second(self.renders.header),
            self.per_second(self.renders.chat),
            self.per_second(self.renders.right_panel),
            busy_ms_per_s / 10.0,
            self.busy.as_secs_f64() * 1000.0 / f64::from(self.frames.max(1)),
        )
    }
}

/// Plays `vsyncs` vsyncs of a 120 Hz display to the window, at most one per [`VSYNC`] of wall
/// time.
fn run_display(ctx: &mut HeadlessAppContext, window: AnyWindowHandle, vsyncs: u32) -> Drawn {
    let start = render_stats::snapshot();
    let mut frames = 0;
    let mut busy = Duration::ZERO;
    let wall_start = Instant::now();
    for vsync in 0..vsyncs {
        if let Some(early) = (wall_start + VSYNC * vsync).checked_duration_since(Instant::now()) {
            std::thread::sleep(early);
        }
        let before = render_stats::snapshot().root;
        let t0 = Instant::now();
        ctx.advance_clock(VSYNC);
        ctx.run_until_parked();
        ctx.update_window(window, |_, window, cx| {
            window.simulate_next_frame(cx);
        })
        .expect("the window is open");
        ctx.run_until_parked();
        busy += t0.elapsed();
        if render_stats::snapshot().root != before {
            frames += 1;
        }
    }
    Drawn {
        vsyncs,
        frames,
        renders: render_stats::snapshot() - start,
        busy,
    }
}

/// Prints frames, renders and busy time per second for a working thread on screen, with a short
/// and a long sidebar.
///
/// `cargo test -p conn-app render_redraws -- --ignored --nocapture`
#[test]
#[ignore = "benchmark: prints frame rates and timings"]
fn working_thread_frame_cost() {
    let seconds: u32 = std::env::var("RENDER_REDRAWS_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    for extra in [0, 120] {
        // One app per thread: the spinners' frame timers are per thread, and a second app on
        // this one would reuse the first one's entity ids.
        std::thread::spawn(move || {
            let (mut ctx, window, _app) = mount_working(extra);
            let drawn = run_display(&mut ctx, window, seconds * VSYNCS_PER_SECOND);
            eprintln!(
                "render_redraws: {} sidebar threads: {drawn}",
                extra + kitchen_sink_shell().threads.len()
            );
        })
        .join()
        .expect("the benchmark thread finishes");
    }
}

/// A working thread animates its shimmer at 30 fps, not at the display's 120 Hz, and those
/// frames rebuild the chat but not the sidebar or the header.
#[test]
fn a_working_thread_draws_thirty_frames_a_second_and_rebuilds_only_the_chat() {
    let (mut ctx, window, _app) = mount_working(0);
    let drawn = run_display(&mut ctx, window, 2 * VSYNCS_PER_SECOND);
    eprintln!("render_redraws: {drawn}");
    // The elapsed-time label can update between shimmer frames.
    assert!(
        (55..=66).contains(&drawn.frames),
        "the shimmer animates at about 30 fps over 2 s: {drawn}"
    );
    assert!(
        drawn.renders.chat >= 55,
        "the chat redraws its shimmer: {drawn}"
    );
    // A minute boundary may refresh relative ages.
    assert!(
        drawn.renders.sidebar <= 3,
        "shimmer frames reuse the sidebar: {drawn}"
    );
    assert!(
        drawn.renders.header <= 1,
        "shimmer frames reuse the header: {drawn}"
    );
}

#[test]
fn status_badge_rings_show_the_row_through_project_and_provider_marks() {
    let (mut ctx, window, _) = mount_thread_in(
        "dark-ocean",
        super::sidebar::agent_sidebar_shell(),
        ThreadState::new("review"),
    );
    for hover in [false, true] {
        let (scale, badges) = ctx
            .update_window(window, |_, window, cx| {
                if hover {
                    let row = window
                        .find_by_label("Write the cache schema migration")
                        .bounds();
                    window.pointer_move(row.center(), None, cx);
                    window.render_frame(cx);
                }
                let badges = [
                    "Waiting: Build Conn Server thread cache",
                    "Working: Write the cache schema migration",
                    "Waiting: Review cache invalidation",
                ]
                .map(|label| (label, window.find_by_label(label).bounds()));
                (window.scale_factor(), badges)
            })
            .expect("the window is open");
        let screenshot = ctx.capture_screenshot(window).expect("a screenshot");
        for (label, bounds) in badges {
            let center = bounds.center();
            let x = f32::from(center.x) * scale;
            let y = f32::from(center.y) * scale;
            // Sample the row in the gap between the badge and title.
            let surface = screenshot.get_pixel((x + 7.5 * scale) as u32, y as u32);
            for (dx, dy) in [(-4.0, 4.0), (4.0, -4.0)] {
                let ring = screenshot.get_pixel((x + dx * scale) as u32, (y + dy * scale) as u32);
                assert_eq!(ring, surface, "{label} ring at ({dx}, {dy}), hover={hover}");
            }
        }
    }
}

/// The nearest distance of any pixel inside `bounds` to `color`, by the sum of channel gaps.
fn nearest_ink(
    screenshot: &image::RgbaImage,
    scale: f32,
    bounds: Bounds<gpui_kit::Pixels>,
    color: conn_theme::Rgba,
) -> i32 {
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as i32;
    let (x0, y0) = (
        f32::from(bounds.origin.x) * scale,
        f32::from(bounds.origin.y) * scale,
    );
    let (w, h) = (
        f32::from(bounds.size.width) * scale,
        f32::from(bounds.size.height) * scale,
    );
    (x0 as u32..(x0 + w) as u32)
        .flat_map(|x| (y0 as u32..(y0 + h) as u32).map(move |y| (x, y)))
        .map(|(x, y)| {
            let p = screenshot.get_pixel(x, y);
            (i32::from(p[0]) - channel(color.r)).abs()
                + (i32::from(p[1]) - channel(color.g)).abs()
                + (i32::from(p[2]) - channel(color.b)).abs()
        })
        .min()
        .unwrap_or(i32::MAX)
}

/// The glyph `path` inside the badge labelled `label`.
fn badge_glyph(
    window: &mut gpui_kit::Window,
    label: &str,
    path: &'static str,
) -> Bounds<gpui_kit::Pixels> {
    let badge = window.find_by_label(label);
    window
        .find_all(path)
        .iter()
        .find(|icon| icon.path().starts_with(badge.path()))
        .unwrap_or_else(|| panic!("{path} in {label}"))
        .bounds()
}

/// Each badge draws its glyph in its colour, in light and dark: blue work, pink goal, amber
/// question, red failure. The turning ones are drawn by the badge layer over the cached rows.
#[test]
fn badges_draw_their_glyphs_in_their_colours_in_light_and_dark() {
    let dashed = "superhero/circle-dashed-dot.svg";
    for theme_id in ["dark-ocean", "t3-code-light"] {
        let tokens = Tokens::derive(&conn_theme::theme_by_id(theme_id).expect("a built-in theme"));
        let scenes = [
            (
                super::sidebar::goal_sidebar_shell(),
                vec![
                    (
                        "Goal: Write the cache schema migration",
                        dashed,
                        tokens.goal,
                        tokens.info,
                    ),
                    (
                        "Goal paused: Foreground sync on resume",
                        "superhero/pause.svg",
                        tokens.goal,
                        tokens.info,
                    ),
                    (
                        "Question: Review cache invalidation",
                        "superhero/help.svg",
                        tokens.warning,
                        tokens.goal,
                    ),
                    (
                        "Failed: Failed thread",
                        "superhero/error-circle.svg",
                        tokens.destructive,
                        tokens.goal,
                    ),
                ],
            ),
            (
                super::sidebar::agent_sidebar_shell(),
                vec![(
                    "Working: Write the cache schema migration",
                    dashed,
                    tokens.info,
                    tokens.goal,
                )],
            ),
        ];
        for (shell, badges) in scenes {
            let (mut ctx, window, _) = mount_thread_in(theme_id, shell, ThreadState::new("idle"));
            let (scale, glyphs) = ctx
                .update_window(window, |_, window, _| {
                    let glyphs: Vec<_> = badges
                        .iter()
                        .map(|(label, path, ink, other)| {
                            let bounds = badge_glyph(window, label, path);
                            assert_eq!(bounds.size, size(px(10.0), px(10.0)), "{label}");
                            (*label, bounds, *ink, *other)
                        })
                        .collect();
                    (window.scale_factor(), glyphs)
                })
                .expect("the window is open");
            let screenshot = ctx.capture_screenshot(window).expect("a screenshot");
            for (label, bounds, ink, other) in glyphs {
                assert!(
                    nearest_ink(&screenshot, scale, bounds, ink) <= 24,
                    "{theme_id} {label}: glyph ink is {ink:?}"
                );
                assert!(
                    nearest_ink(&screenshot, scale, bounds, other) > 60,
                    "{theme_id} {label}: no {other:?} in the glyph"
                );
            }
        }
    }
}

/// An empty window to take the activation away from the app's.
struct Elsewhere;

impl gpui_kit::Render for Elsewhere {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::div()
    }
}

/// Activates `window`, as clicking into it would.
fn activate(ctx: &mut HeadlessAppContext, window: AnyWindowHandle) {
    ctx.update_window(window, |_, window, _| window.activate_window())
        .expect("the window is open");
    ctx.run_until_parked();
}

/// Moves the activation to another window.
fn deactivate(ctx: &mut HeadlessAppContext) {
    let other = ctx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                focus: false,
                show: false,
                ..Default::default()
            },
            cx,
            |_, cx| cx.new(|_| Elsewhere),
        )
        .expect("a window")
    });
    activate(ctx, other.0);
}

/// The badges' layers, recorded: the headless window has no Core Animation.
type Recorded = std::rc::Rc<std::cell::RefCell<crate::turning::testing::Recorded>>;

/// [`mount_thread_in`] with a recorder in place of the turning glyphs' Core Animation layers.
fn mount_with_layers(
    shell: ShellState,
) -> (
    HeadlessAppContext,
    AnyWindowHandle,
    Entity<ConnApp>,
    Recorded,
) {
    mount_thread_with_layers(shell, ThreadState::new("idle"))
}

/// [`mount_with_layers`] with `thread` open.
fn mount_thread_with_layers(
    shell: ShellState,
    thread: ThreadState,
) -> (
    HeadlessAppContext,
    AnyWindowHandle,
    Entity<ConnApp>,
    Recorded,
) {
    let (mut ctx, window, app) = mount_thread_in("dark-ocean", shell, thread);
    let recorded = Recorded::default();
    ctx.update(|cx| {
        let host = app.read(cx).turning_for_test();
        host.update(cx, |host, cx| {
            host.set_layers_for_test(Box::new(crate::turning::testing::Recorder(
                recorded.clone(),
            )));
            cx.notify();
        });
    });
    // The new layers take the badges over once they have stood still.
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 2);
    (ctx, window, app, recorded)
}

/// Whether GPUI painted the turning glyphs in the last frame.
fn gpui_painted(ctx: &mut HeadlessAppContext, app: &Entity<ConnApp>) -> bool {
    ctx.update(|cx| {
        let host = app.read(cx).turning_for_test();
        host.read(cx).gpui_painted_for_test()
    })
}

/// Core Animation turns the working badges, so GPUI draws no frame for them, with the window in
/// front or at the back. In front they turn; at the back, and with reduced motion, they stand.
#[test]
fn turning_badges_draw_no_gpui_frames() {
    let (mut ctx, window, app, layers) = mount_with_layers(super::sidebar::agent_sidebar_shell());
    let slots = |layers: &Recorded| layers.borrow().slots.len();
    assert_eq!(slots(&layers), 2, "the two working agents have layers");
    assert!(!gpui_painted(&mut ctx, &app), "Core Animation draws them");
    assert!(!layers.borrow().hidden);

    // At the back: still, no frames.
    let drawn = run_display(&mut ctx, window, VSYNCS_PER_SECOND);
    assert!(drawn.frames <= 1, "a window at the back: {drawn}");
    assert!(
        !layers.borrow().running,
        "a window at the back stands still"
    );

    // In front: turning, still no frames.
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(layers.borrow().running, "a window in front turns");
    let drawn = run_display(&mut ctx, window, 2 * VSYNCS_PER_SECOND);
    assert!(drawn.frames <= 1, "a window in front: {drawn}");
    assert!(!gpui_painted(&mut ctx, &app));

    // Reduced motion: still.
    ctx.update(|cx| cx.set_reduce_motion(true));
    deactivate(&mut ctx);
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(!layers.borrow().running, "reduced motion stands still");
    let drawn = run_display(&mut ctx, window, VSYNCS_PER_SECOND);
    assert!(drawn.frames <= 1, "reduced motion: {drawn}");

    // Back again: it stops at once.
    ctx.update(|cx| cx.set_reduce_motion(false));
    deactivate(&mut ctx);
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(layers.borrow().running);
    deactivate(&mut ctx);
    assert!(!layers.borrow().running, "a window sent to the back stops");
}

/// GPUI paints the badges while an overlay covers them (Core Animation's layers sit above every
/// GPUI pixel and hide), and hands them back once it closes: a root menu, a hover card a cached
/// region draws, and a tooltip.
#[test]
fn an_overlay_hides_the_layers_and_gpui_paints_the_badges() {
    let (mut ctx, window, app, layers) = mount_with_layers(super::sidebar::agent_sidebar_shell());
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    let covered = |ctx: &mut HeadlessAppContext, layers: &Recorded| {
        (gpui_painted(ctx, &app), layers.borrow().hidden)
    };
    assert_eq!(covered(&mut ctx, &layers), (false, false));

    type Open = Box<dyn Fn(&mut ConnApp, &mut gpui_kit::Context<'_, ConnApp>)>;
    let overlays: [(&str, Open, Open); 2] = [
        (
            "thread menu",
            Box::new(|app, cx| {
                app.open_thread_menu(
                    "cache".to_owned(),
                    gpui_kit::point(px(120.0), px(140.0)),
                    cx,
                );
            }),
            Box::new(|app, cx| app.close_thread_menu_for_test(cx)),
        ),
        (
            "hover card",
            Box::new(|app, cx| app.open_thread_hover_for_test("cache", cx)),
            Box::new(|app, cx| app.dismiss_thread_hover(cx)),
        ),
    ];
    for (name, open, close) in overlays {
        ctx.update(|cx| app.update(cx, |app, cx| open(app, cx)));
        run_display(&mut ctx, window, 4);
        assert_eq!(covered(&mut ctx, &layers), (true, true), "{name} open");
        assert!(!layers.borrow().running, "{name}: covered badges stand");
        ctx.update(|cx| app.update(cx, |app, cx| close(app, cx)));
        run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
        assert_eq!(covered(&mut ctx, &layers), (false, false), "{name} closed");
        assert!(layers.borrow().running, "{name}: they turn again");
    }
}

/// The turn list (two prompts or more) is an overlay at the chat's left edge. It cannot reach
/// the sidebar, so the sidebar's badges keep turning under Core Animation: no GPUI frames and no
/// hidden layers.
#[test]
fn the_turn_list_leaves_the_sidebar_badges_turning() {
    use conn_state::{ItemStatus, TimelineEntry};
    // Two turns: prompt, reply, prompt, reply.
    let mut thread = ThreadState::new("idle");
    thread.synchronized = true;
    for turn in 1..=2 {
        thread.entries.push(TimelineEntry::User {
            id: format!("u-{turn}"),
            text: format!("Prompt number {turn}"),
            created_by_agent: false,
            sender: None,
            created_at: Some(format!("2026-11-22T15:0{turn}:00.000Z")),
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some(format!("run-{turn}")),
        });
        thread.entries.push(TimelineEntry::Assistant {
            id: format!("a-{turn}"),
            markdown: format!("Reply number {turn}"),
            streaming: false,
            created_at: Some(format!("2026-11-22T15:0{turn}:30.000Z")),
            run_id: Some(format!("run-{turn}")),
            status: ItemStatus::Completed,
        });
    }
    let (mut ctx, window, app, layers) =
        mount_thread_with_layers(super::sidebar::agent_sidebar_shell(), thread);
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    // The turn list registers as an overlay (the only one), and reaches no badge.
    let overlays = ctx.update(|cx| {
        let host = app.read(cx).turning_for_test();
        host.read(cx).last_overlays_for_test()
    });
    assert_eq!(overlays.len(), 1, "the turn list is drawn: {overlays:?}");
    let slots = layers.borrow().slots.clone();
    assert!(
        slots
            .iter()
            .all(|slot| !overlays[0].intersects(&slot.bounds)),
        "the turn list at the chat's edge reaches no sidebar badge: {overlays:?}"
    );
    assert_eq!(layers.borrow().slots.len(), 2);
    assert!(!layers.borrow().hidden, "the layers show");
    assert!(layers.borrow().running, "and turn");
    assert!(!gpui_painted(&mut ctx, &app), "GPUI paints no badge");
    let drawn = run_display(&mut ctx, window, 2 * VSYNCS_PER_SECOND);
    assert!(
        drawn.frames <= 1,
        "the turning badges draw no frames: {drawn}"
    );
    assert!(!layers.borrow().hidden && layers.borrow().running);
}

/// The goal objective's tooltip on a turning goal badge covers the badges while it shows.
#[test]
fn the_goal_tooltip_on_a_badge_hides_the_layers() {
    let (mut ctx, window, app, layers) = mount_with_layers(super::sidebar::goal_sidebar_shell());
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(!layers.borrow().hidden);
    let badge = ctx
        .update_window(window, |_, window, _| {
            window
                .find_by_label("Goal: Write the cache schema migration")
                .bounds()
        })
        .expect("the window is open");
    ctx.update_window(window, |_, window, cx| {
        window.pointer_move(badge.center(), None, cx);
    })
    .expect("the window is open");
    // Past the tooltip's 600 ms delay.
    run_display(&mut ctx, window, VSYNCS_PER_SECOND);
    assert!(
        gpui_painted(&mut ctx, &app),
        "GPUI paints the badges under it"
    );
    assert!(layers.borrow().hidden, "the layers hide");

    ctx.update_window(window, |_, window, cx| {
        window.pointer_move(gpui_kit::point(px(1200.0), px(800.0)), None, cx);
    })
    .expect("the window is open");
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(!layers.borrow().hidden, "tooltip gone: the layers are back");
    assert!(!gpui_painted(&mut ctx, &app));
}

/// While rows move, GPUI paints the badges in the same frame as their rows, and Core
/// Animation takes them back once nothing has moved for [`crate::turning::SETTLE`], with one
/// frame of overlap.
#[test]
fn a_moving_badge_is_painted_by_gpui_until_it_settles() {
    let (mut ctx, window, app, layers) = mount_with_layers(super::sidebar::agent_sidebar_shell());
    assert!(!gpui_painted(&mut ctx, &app));
    let before = layers.borrow().slots.clone();
    // Unpinning the first thread moves it, and the agent under it, below the other pinned one.
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = super::sidebar::agent_sidebar_shell();
            for thread in &mut shell.threads {
                if thread.id == "cache" {
                    thread.pinned_at = None;
                }
            }
            app.set_shell(shell, cx);
        });
    });
    run_display(&mut ctx, window, 1);
    assert_ne!(layers.borrow().slots, before, "the badges moved");
    assert!(
        gpui_painted(&mut ctx, &app),
        "GPUI paints the badges while they move"
    );
    assert!(
        !layers.borrow().hidden,
        "the first moving frame keeps the layers under GPUI's glyphs"
    );
    // It moves on (pinned again): GPUI alone.
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(super::sidebar::agent_sidebar_shell(), cx)
        });
    });
    run_display(&mut ctx, window, 1);
    assert_eq!(layers.borrow().slots, before, "back in place");
    assert!(gpui_painted(&mut ctx, &app));
    assert!(layers.borrow().hidden, "then GPUI alone");
    // Standing still for the settle time: one frame of both, then Core Animation alone.
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(
        !gpui_painted(&mut ctx, &app),
        "settled: Core Animation again"
    );
    assert!(!layers.borrow().hidden);
    assert_eq!(layers.borrow().slots.len(), 2);
}

/// Closing the sidebar takes its badges' layers away; opening it brings them back.
#[test]
fn collapsing_the_sidebar_clears_its_slots() {
    let (mut ctx, window, app, layers) = mount_with_layers(super::sidebar::agent_sidebar_shell());
    assert_eq!(layers.borrow().slots.len(), 2);
    ctx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(
        layers.borrow().slots.is_empty(),
        "no layers for a closed sidebar"
    );
    assert!(!gpui_painted(&mut ctx, &app));
    ctx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert_eq!(layers.borrow().slots.len(), 2, "back with the sidebar");
}

/// With no turning badge on screen nothing draws, even in front.
#[test]
fn a_sidebar_without_a_turning_badge_draws_no_frames() {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;
    let mut shell = super::sidebar::agent_sidebar_shell();
    for thread in &mut shell.threads {
        if matches!(thread.status, Status::Running | Status::Starting) {
            thread.status = Status::Completed;
        }
        thread.activity_run_status = None;
    }
    let (mut ctx, window, _app, layers) = mount_with_layers(shell);
    activate(&mut ctx, window);
    ctx.update_window(window, |_, window, _| {
        assert!(
            window
                .find_all("superhero/circle-dashed-dot.svg")
                .is_empty(),
            "no turning badge"
        );
    })
    .expect("the window is open");
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    let drawn = run_display(&mut ctx, window, 2 * VSYNCS_PER_SECOND);
    assert!(drawn.frames <= 1, "nothing turns: {drawn}");
    assert!(layers.borrow().slots.is_empty());
    assert!(!layers.borrow().running);
}

/// With the cached regions, a change to the app still reaches the sidebar and the header on the
/// next frame without a forced refresh: a renamed thread shows its new title in its row, and the
/// header, which draws the open thread's title, rebuilds.
#[test]
fn a_renamed_thread_shows_its_new_title_in_the_sidebar_and_header() {
    let (mut ctx, window, app) = mount_working(0);
    let renamed = "Renamed while the shimmer runs";
    let before = render_stats::snapshot();
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = busy_shell(0);
            for thread in &mut shell.threads {
                if thread.id == WORKING {
                    thread.title = renamed.to_owned();
                }
            }
            app.set_shell(shell, cx);
        });
    });
    ctx.run_until_parked();
    let renders = render_stats::snapshot() - before;
    assert!(
        renders.sidebar >= 1 && renders.header >= 1,
        "a shell change rebuilds the sidebar and the header: {renders:?}"
    );
    let labels = ctx
        .update_window(window, |_, window, _| {
            window
                .elements()
                .iter()
                .filter_map(|e| e.label().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .expect("the window is open");
    assert!(
        labels.iter().any(|label| label == renamed),
        "the row shows the new title: {labels:?}"
    );
    assert!(
        !labels
            .iter()
            .any(|label| label == "Unselected background working thread"),
        "the old title is gone"
    );
}

/// Whether a row shows `label`, in the frame last drawn: no forced refresh, so a cached region
/// that missed a change still shows the old frame.
fn labelled_now(cx: &mut gpui_kit::TestAppContext, window: AnyWindowHandle, label: &str) -> bool {
    cx.update_window(window, |_, window, _| {
        window.try_find_by_label(label).is_some()
    })
    .unwrap_or(false)
}

/// The jump numbers show and hide in the cached sidebar on the frames that follow, without a
/// forced refresh.
#[gpui_kit::test]
fn the_jump_numbers_reach_the_cached_sidebar(cx: &mut gpui_kit::TestAppContext) {
    let (window, app) = super::mount_kitchen_sink(cx);
    let _ = cx.update_window(window, |_, window, cx| {
        let root = app.read(cx).root_focus_for_test();
        window.focus(&root, cx);
    });
    cx.run_until_parked();
    assert!(
        !labelled_now(cx, window, "⌘1"),
        "no numbers before ⌘ is held"
    );

    let _ = cx.update_window(window, |_, window, cx| {
        window.change_modifiers(
            gpui_kit::Modifiers {
                platform: true,
                ..gpui_kit::Modifiers::default()
            },
            cx,
        );
    });
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    assert!(
        labelled_now(cx, window, "⌘1"),
        "the rows wear their numbers once ⌘ has been held"
    );

    let _ = cx.update_window(window, |_, window, cx| {
        window.change_modifiers(gpui_kit::Modifiers::default(), cx);
    });
    cx.run_until_parked();
    assert!(!labelled_now(cx, window, "⌘1"), "released");
}

/// Renders a working thread offscreen in Dark Ocean and Light twice: as the frame loop draws it,
/// with the cached sidebar and header, and after a forced full rebuild. Only the moving shimmer
/// band may differ between the two. It opens no window on screen and takes no focus.
///
/// `CONN_RENDER_SHOTS_DIR=<dir> cargo test -p conn-app render_working_thread_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_RENDER_SHOTS_DIR"]
fn render_working_thread_screenshots() {
    let Some(dir) = std::env::var_os("CONN_RENDER_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("an output folder");
    for (theme_id, label) in [("dark-ocean", "dark"), ("t3-code-light", "light")] {
        let dir = dir.clone();
        std::thread::spawn(move || {
            let (mut ctx, window, _app) = mount_working_in(theme_id, 0);
            run_display(&mut ctx, window, VSYNCS_PER_SECOND);
            let cached = ctx.capture_screenshot(window).expect("a screenshot");
            ctx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("a frame");
            let rebuilt = ctx.capture_screenshot(window).expect("a screenshot");
            let differing: Vec<(u32, u32)> = cached
                .enumerate_pixels()
                .filter(|(x, y, pixel)| rebuilt.get_pixel(*x, *y) != *pixel)
                .map(|(x, y, _)| (x, y))
                .collect();
            let span = |pick: fn(&(u32, u32)) -> u32| {
                let values = differing.iter().map(pick);
                (values.clone().min(), values.max())
            };
            eprintln!(
                "render_redraws: {label}: {} of {} pixels differ between the cached and the \
                 rebuilt frame, x {:?}, y {:?} (device pixels)",
                differing.len(),
                cached.width() * cached.height(),
                span(|p| p.0),
                span(|p| p.1),
            );
            cached
                .save(dir.join(format!("working-{label}.png")))
                .expect("a saved PNG");
            rebuilt
                .save(dir.join(format!("working-{label}-rebuilt.png")))
                .expect("a saved PNG");
        })
        .join()
        .expect("the screenshot thread finishes");
    }
}

/// Renders the selected agent and the exposed shell corners at the lab's window bounds.
#[test]
#[ignore = "writes PNGs; set CONN_RENDER_SHOTS_DIR"]
fn render_agent_sidebar_screenshots() {
    let Some(dir) = std::env::var_os("CONN_RENDER_SHOTS_DIR") else {
        return;
    };
    for (theme, name) in [("dark-ocean", "dark"), ("t3-code-light", "light")] {
        let dir = std::path::PathBuf::from(&dir);
        std::thread::spawn(move || {
            let (mut ctx, window, app) = mount_thread_in(
                theme,
                super::sidebar::agent_sidebar_shell(),
                ThreadState::new("review"),
            );
            ctx.capture_screenshot(window)
                .expect("a screenshot")
                .save(dir.join(format!("native-{name}.png")))
                .expect("a saved PNG");

            ctx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| app.toggle_thread_details(window, cx));
            })
            .expect("the window is open");
            ctx.run_until_parked();
            ctx.capture_screenshot(window)
                .expect("a screenshot with Thread Details")
                .save(dir.join(format!("native-details-{name}.png")))
                .expect("a saved PNG");

            ctx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.toggle_thread_details(window, cx);
                    app.select_right_panel_tab(conn_state::RightPanelTab::Files, cx);
                });
            })
            .expect("the window is open");
            ctx.run_until_parked();
            ctx.capture_screenshot(window)
                .expect("a screenshot with the right panel")
                .save(dir.join(format!("native-panel-{name}.png")))
                .expect("a saved PNG");

            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.toggle_sidebar(cx);
                    app.toggle_right_panel_maximized(cx);
                });
            });
            ctx.run_until_parked();
            ctx.capture_screenshot(window)
                .expect("a screenshot with only the right panel")
                .save(dir.join(format!("native-maximized-{name}.png")))
                .expect("a saved PNG");
        })
        .join()
        .expect("the screenshot thread finishes");
    }
}

/// The kitchen-sink shell with a goal on its selected thread, which a run is checking when
/// `checking`.
fn goal_shell(checking: bool) -> ShellState {
    let mut shell = kitchen_sink_shell();
    let thread = shell
        .threads
        .iter_mut()
        .find(|t| t.id == GOAL_THREAD)
        .expect("the kitchen-sink thread");
    thread.provider_instance_id = "claudeAgent".to_owned();
    thread.status = conn_contract::from_json(serde_json::json!(if checking {
        "running"
    } else {
        "completed"
    }))
    .expect("a thread status");
    thread.goal = Some(
        conn_contract::from_json(serde_json::json!({
            "status": "active", "objective": "Make every test in the suite pass", "checks": 2
        }))
        .expect("a goal row"),
    );
    shell
}

const GOAL_THREAD: &str = "thread-selected";

/// The goal tray's bounds: the status element `Goal <status>. …`.
fn goal_tray(ctx: &mut HeadlessAppContext, window: AnyWindowHandle) -> Bounds<gpui_kit::Pixels> {
    ctx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .elements()
            .iter()
            .find(|e| {
                e.label().is_some_and(|l| {
                    l.starts_with("Goal checking. ") || l.starts_with("Goal active. ")
                })
            })
            .map(|e| e.bounds())
            .expect("a goal tray")
    })
    .expect("the window is open")
}

/// The recorded layers inside the goal tray.
fn tray_slots(
    ctx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    layers: &Recorded,
) -> Vec<crate::turning::Slot> {
    let tray = goal_tray(ctx, window);
    layers
        .borrow()
        .slots
        .iter()
        .filter(|slot| tray.contains(&slot.bounds.center()))
        .cloned()
        .collect()
}

fn mount_goal(
    checking: bool,
) -> (
    HeadlessAppContext,
    AnyWindowHandle,
    Entity<ConnApp>,
    Recorded,
) {
    let mut thread = ThreadState::new(GOAL_THREAD);
    thread.synchronized = true;
    mount_thread_with_layers(goal_shell(checking), thread)
}

/// A checking goal's glyph is one turning layer in the tray, the goal pink, 14px square: Core
/// Animation turns it and GPUI draws no frame for it, in front or at the back.
#[test]
fn a_checking_goal_turns_its_tray_glyph_without_gpui_frames() {
    let (mut ctx, window, app, layers) = mount_goal(true);
    let slots = tray_slots(&mut ctx, window, &layers);
    assert_eq!(slots.len(), 1, "one turning glyph in the tray: {slots:?}");
    let slot = &slots[0];
    assert_eq!(slot.glyph.as_ref(), "superhero/circle-dashed-dot.svg");
    assert_eq!(f32::from(slot.bounds.size.width), 14.0);
    let tokens = ctx.update(|cx| app.read(cx).tokens_for_test().clone());
    assert_eq!(slot.color, crate::theme::hsla(tokens.goal));
    assert!(!gpui_painted(&mut ctx, &app), "Core Animation draws it");

    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(layers.borrow().running, "it turns in front");
    let drawn = run_display(&mut ctx, window, 2 * VSYNCS_PER_SECOND);
    assert!(drawn.frames <= 1, "no GPUI frames while it turns: {drawn}");
    assert!(!gpui_painted(&mut ctx, &app));
}

/// An active goal (no run checking it) keeps a still GPUI glyph: no turning layer in the tray.
#[test]
fn an_active_goal_registers_no_turning_glyph() {
    let (mut ctx, window, _app, layers) = mount_goal(false);
    assert!(tray_slots(&mut ctx, window, &layers).is_empty());
    ctx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let label = window
            .elements()
            .iter()
            .filter_map(|e| e.label().map(|l| l.to_string()))
            .find(|l| l.starts_with("Goal active. "))
            .expect("an active goal tray");
        // A still GPUI glyph inside the tray.
        badge_glyph(window, &label, "superhero/circle-dashed-dot.svg");
    })
    .expect("the window is open");
}

/// The tray glyph hides under a menu (GPUI paints it there) and comes back to Core Animation
/// once it closes; a tooltip out of its reach leaves it turning.
#[test]
fn the_tray_glyph_hides_under_a_menu_or_tooltip() {
    let (mut ctx, window, app, layers) = mount_goal(true);
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(!layers.borrow().hidden);

    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_menu(
                GOAL_THREAD.to_owned(),
                gpui_kit::point(px(120.0), px(140.0)),
                cx,
            );
        })
    });
    run_display(&mut ctx, window, 4);
    assert!(layers.borrow().hidden, "a menu hides the layers");
    assert!(
        gpui_painted(&mut ctx, &app),
        "GPUI paints the glyph under it"
    );
    ctx.update(|cx| app.update(cx, |app, cx| app.close_thread_menu_for_test(cx)));
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(!layers.borrow().hidden && !gpui_painted(&mut ctx, &app));

    // The Edit button's tooltip.
    let edit = ctx
        .update_window(window, |_, window, _| {
            window.find_by_label("Edit goal").bounds()
        })
        .expect("the window is open");
    ctx.update_window(window, |_, window, cx| {
        window.pointer_move(edit.center(), None, cx);
    })
    .expect("the window is open");
    run_display(&mut ctx, window, VSYNCS_PER_SECOND);
    // An overlay hides only the glyphs it can reach (`conn_ui::overlay::reach`): Edit's tip,
    // at the tray's far end, does not reach the glyph at its start, which keeps turning.
    let tray = goal_tray(&mut ctx, window);
    assert!(
        edit.center().x - tray.left() > px(300.0),
        "the Edit button sits far from the glyph"
    );
    assert!(
        !layers.borrow().hidden,
        "a tooltip out of reach leaves the layer"
    );
    assert!(!gpui_painted(&mut ctx, &app));
    ctx.update_window(window, |_, window, cx| {
        window.pointer_move(gpui_kit::point(px(1200.0), px(100.0)), None, cx);
    })
    .expect("the window is open");
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(!layers.borrow().hidden, "tooltip gone: the layer is back");
}

/// The tray sits at the chat's bottom edge: the timeline scrolling and the composer growing
/// (the card grows upward) leave its glyph's layer where it was, in the tray, with Core
/// Animation drawing it. When the tray does move (the sidebar closing shifts the chat), GPUI
/// paints the glyph in the same frame, then hands it back once it stands still.
#[test]
fn the_tray_glyph_stays_placed_while_the_chat_scrolls_or_the_composer_grows() {
    let (mut ctx, window, app, layers) = mount_goal(true);
    activate(&mut ctx, window);
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    let placed = tray_slots(&mut ctx, window, &layers);
    assert_eq!(placed.len(), 1);

    ctx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.scroll_timeline_by_for_test(-400.0, cx));
    });
    run_display(&mut ctx, window, 2);
    assert_eq!(tray_slots(&mut ctx, window, &layers), placed, "scrolled");
    assert!(!gpui_painted(&mut ctx, &app));

    let card_before = ctx
        .update_window(window, |_, w, _| {
            w.find_by_label("Message input card").bounds()
        })
        .expect("the window is open");
    ctx.update_window(window, |_, window, cx| {
        let chat = app.read(cx).chat_for_test();
        let composer = chat.read(cx).composer_for_test();
        composer.update(cx, |composer, cx| {
            composer.set_text_for_test("one\ntwo\nthree\nfour\nfive\nsix", window, cx);
        });
    })
    .expect("the window is open");
    run_display(&mut ctx, window, 4);
    let card_after = ctx
        .update_window(window, |_, w, _| {
            w.find_by_label("Message input card").bounds()
        })
        .expect("the window is open");
    assert!(
        card_after.size.height > card_before.size.height,
        "the composer grew: {card_before:?} -> {card_after:?}"
    );
    assert_eq!(
        tray_slots(&mut ctx, window, &layers),
        placed,
        "composer grew"
    );
    assert!(!gpui_painted(&mut ctx, &app));

    // The sidebar closes: the chat, and the tray with it, move left.
    ctx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
    run_display(&mut ctx, window, 1);
    let moved = layers.borrow().slots.clone();
    assert_eq!(moved.len(), 1, "only the tray glyph is left: {moved:?}");
    assert!(
        moved[0].bounds.origin.x < placed[0].bounds.origin.x,
        "it moved"
    );
    assert!(
        gpui_painted(&mut ctx, &app),
        "GPUI paints it while it moves"
    );
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(
        !gpui_painted(&mut ctx, &app),
        "settled: Core Animation again"
    );
    assert!(!layers.borrow().hidden);
    assert_eq!(tray_slots(&mut ctx, window, &layers), moved, "in the tray");
}

/// A run ending (Checking → Active) takes the tray's turning layer away: the glyph stands still.
#[test]
fn a_goal_going_from_checking_to_active_drops_its_turning_layer() {
    let (mut ctx, window, app, layers) = mount_goal(true);
    assert_eq!(tray_slots(&mut ctx, window, &layers).len(), 1);
    // The run ends: the shell says so, and the chat takes the thread's goal again.
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(goal_shell(false), cx);
            let mut thread = ThreadState::new(GOAL_THREAD);
            thread.synchronized = true;
            app.set_thread_for_test(GOAL_THREAD.to_owned(), thread, cx);
        })
    });
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    let status = ctx.update(|cx| {
        app.read(cx)
            .chat_for_test()
            .read(cx)
            .goal_banner_for_test()
            .map(|b| b.status.label())
    });
    assert_eq!(status, Some("Active"));
    assert!(
        tray_slots(&mut ctx, window, &layers).is_empty(),
        "an active goal has no turning layer"
    );
}

/// A maximized right panel hides the chat: the tray's turning layer goes with it, and comes back
/// with the chat.
#[test]
fn a_maximized_panel_clears_the_tray_glyph() {
    let (mut ctx, window, app, layers) = mount_goal(true);
    let placed = tray_slots(&mut ctx, window, &layers);
    assert_eq!(placed.len(), 1);
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.toggle_right_panel(cx);
            app.toggle_right_panel_maximized(cx);
        })
    });
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert!(
        !layers
            .borrow()
            .slots
            .iter()
            .any(|slot| slot.glyph == placed[0].glyph
                && slot.color == placed[0].color
                && slot.bounds.size == placed[0].bounds.size
                && slot.bounds.origin.y == placed[0].bounds.origin.y),
        "no tray layer behind the maximized panel: {:?}",
        layers.borrow().slots
    );
    ctx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel_maximized(cx)));
    run_display(&mut ctx, window, VSYNCS_PER_SECOND / 4);
    assert_eq!(
        tray_slots(&mut ctx, window, &layers).len(),
        1,
        "back with the chat"
    );
}
