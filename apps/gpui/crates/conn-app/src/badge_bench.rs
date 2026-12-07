//! A real-window bench of the turning glyphs (`--features badge-bench`,
//! `CONN_BADGE_BENCH=<turning badges>`). Never in a release build.
//!
//! Opens a `ConnApp` window on the demo path (no server; point `HOME` somewhere disposable),
//! and runs a fixed script: unfocused and focused (each turning, then held by reduced motion),
//! scroll, resize, sidebar collapse and row reflow. Only `focused` activates the app. Each
//! phase prints one `BENCH` line: app CPU (`getrusage`, all threads), GPUI frames (root renders)
//! and WindowServer CPU (`ps`).
//!
//! - `CONN_GPUI_WINDOW=x,y,w,h` places the window (the bench used a side display).
//! - `CONN_BADGE_PHASES=unfocused,focused,scroll,resize,collapse,reflow` picks phases.
//! - `CONN_BADGE_REF=1` makes GPUI paint a magenta box around each turning slot, and
//!   `CONN_BADGE_CAPTURE=<helper>` starts a ScreenCaptureKit helper on the phase
//!   `CONN_BADGE_CAPTURE_PHASE` names, which checks the glyph sits in its box in every composite.
//! - `CONN_BADGE_STILL=1` holds the turn (reduced motion) for a pixel comparison.

use std::rc::Rc;
use std::time::{Duration, Instant};

use conn_theme::Tokens;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Modifiers, PlatformInput, ScrollDelta,
    ScrollEvent, TitlebarOptions, TouchPhase, Window, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, point, px, size,
};

use crate::app::ConnApp;

/// Rows in the bench sidebar: enough to scroll.
const ROWS: usize = 80;

/// The number of turning badges the bench asks for, if it runs.
pub(crate) fn requested() -> Option<usize> {
    std::env::var("CONN_BADGE_BENCH").ok()?.trim().parse().ok()
}

fn cpu_time() -> Duration {
    // SAFETY: `getrusage` writes one `rusage` into the zeroed value it is given.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &raw mut usage);
        let time = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec.unsigned_abs())
                + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
        };
        time(usage.ru_utime) + time(usage.ru_stime)
    }
}

/// WindowServer's CPU time so far, from `ps` (10 ms resolution).
fn window_server_time() -> Option<Duration> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "time=,comm="])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.trim_end().ends_with("/WindowServer"))?;
    let time = line.split_whitespace().next()?;
    let mut secs = 0.0_f64;
    for part in time.split(':') {
        secs = secs * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(Duration::from_secs_f64(secs))
}

/// What one phase cost.
struct Sample {
    started: Instant,
    cpu: Duration,
    ws: Option<Duration>,
    frames: u64,
}

fn frames_so_far() -> u64 {
    crate::render_stats::snapshot().root
}

fn begin() -> Sample {
    Sample {
        started: Instant::now(),
        cpu: cpu_time(),
        ws: window_server_time(),
        frames: frames_so_far(),
    }
}

fn end(phase: &str, turning: usize, sample: &Sample) {
    let wall = sample.started.elapsed().as_secs_f64();
    let cpu = cpu_time().saturating_sub(sample.cpu).as_secs_f64();
    let ws = match (sample.ws, window_server_time()) {
        (Some(a), Some(b)) => format!("{:.2}", b.saturating_sub(a).as_secs_f64() / wall * 100.0),
        _ => "n/a".to_owned(),
    };
    let frames = frames_so_far() - sample.frames;
    eprintln!(
        "BENCH phase={phase} turning={turning} secs={wall:.1} app_cpu_pct={:.3} app_cpu_ms={:.1} \
         frames={frames} fps={:.1} ws_cpu_pct={ws}",
        cpu / wall * 100.0,
        cpu * 1000.0,
        frames as f64 / wall,
    );
}

async fn sleep(cx: &mut AsyncApp, secs: f64) {
    cx.background_executor()
        .timer(Duration::from_secs_f64(secs))
        .await;
}

async fn frame_phase(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    phase: &str,
    turning: usize,
    secs: f64,
    step: Rc<dyn Fn(u32, &mut Window, &mut App)>,
) {
    // The capture helper records the phase named by `CONN_BADGE_CAPTURE_PHASE` (default scroll).
    let capture_phase =
        std::env::var("CONN_BADGE_CAPTURE_PHASE").unwrap_or_else(|_| "scroll".to_owned());
    if let Ok(helper) = std::env::var("CONN_BADGE_CAPTURE")
        && capture_phase == phase
    {
        let number = cx
            .update_window(window, |_, window, _| window_number(window))
            .ok()
            .flatten()
            .unwrap_or(-1);
        let out = std::env::var("CONN_BADGE_CAPTURE_DIR")
            .unwrap_or_else(|_| "/tmp/ca-spike/frames".to_owned());
        let _ = std::process::Command::new(helper)
            .args([number.to_string(), format!("{:.1}", secs - 0.3), out])
            .spawn();
        sleep(cx, 0.8).await;
    }
    // Events come from a 120 Hz timer, as a trackpad's do, not from the frames they cause.
    let sample = begin();
    let started = Instant::now();
    let mut n = 0_u32;
    while started.elapsed().as_secs_f64() < secs {
        let _ = cx.update_window(window, |_, window, cx| step(n, window, cx));
        n += 1;
        let next = started + Duration::from_nanos(8_333_333 * u64::from(n));
        let wait = next.saturating_duration_since(Instant::now());
        cx.background_executor().timer(wait).await;
    }
    sleep(cx, 0.2).await;
    end(phase, turning, &sample);
    sleep(cx, 0.5).await;
}

fn window_number(window: &Window) -> Option<isize> {
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: the window's live NSView, on the main thread; `-window` and `-windowNumber` take no
    // arguments.
    unsafe {
        let view: &AnyObject = handle.ns_view.cast::<AnyObject>().as_ref();
        let ns_window: *mut AnyObject = objc2::msg_send![view, window];
        if ns_window.is_null() {
            return None;
        }
        Some(objc2::msg_send![&*ns_window, windowNumber])
    }
}

/// Opens the bench window and runs the script; quits when done.
pub(crate) fn run(turning: usize, theme_id: String, tokens: Tokens, cx: &mut App) {
    let [x, y, w, h] = crate::live::window_from_env().unwrap_or([60.0, 80.0, 900.0, 640.0]);
    let opened = gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(x), px(y)),
                size(px(w), px(h)),
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("Conn badge bench".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(16.0), px(15.0))),
            }),
            window_background: WindowBackgroundAppearance::Transparent,
            focus: false,
            show: true,
            app_id: Some("conn-badge-bench".into()),
            ..Default::default()
        },
        cx,
        move |window, cx| {
            cx.new(|cx| {
                ConnApp::new_with_boot_theme(
                    theme_id,
                    tokens,
                    crate::theme_boot::BootTheme::default(),
                    None,
                    window,
                    cx,
                )
            })
        },
    );
    let Ok((window, app)) = opened else {
        eprintln!("BENCH error: no window");
        cx.quit();
        return;
    };
    app.update(cx, |app, cx| {
        app.set_shell(crate::fixture::badge_bench_shell(ROWS, turning, 0), cx);
        app.select_bench_thread(cx);
    });
    let number = window
        .update(cx, |_, window, _| window_number(window))
        .ok()
        .flatten();
    eprintln!("BENCH window_number={}", number.unwrap_or(-1));

    cx.spawn(async move |cx| {
        let phases = std::env::var("CONN_BADGE_PHASES")
            .unwrap_or_else(|_| "unfocused,scroll,resize,collapse,reflow".to_owned());
        let has = |p: &str| phases.split(',').any(|q| q == p);
        // `CONN_BADGE_STILL=1`: reduced motion from the start, so the layers stand at phase 0
        // (the glyph's own angle), for a pixel comparison with GPUI's glyph.
        if std::env::var_os("CONN_BADGE_STILL").is_some() {
            let _ = cx.update_window(window, |_, window, cx| {
                cx.set_reduce_motion(true);
                window.refresh();
            });
        }
        // Settle: first layout, images, the scrollbars shown at mount.
        sleep(cx, 4.0).await;

        let visible = cx
            .update_window(window, |_, window, _| window.is_visible())
            .unwrap_or(false);
        eprintln!("BENCH visible_not_occluded={visible}");
        // Each state measures the glyphs turning (as the app would) and held by reduced motion,
        // in the same run, and logs the Core Animation root's timing. Unfocused first: the
        // window has never been activated.
        for state in ["unfocused", "focused"] {
            if !has(state) {
                continue;
            }
            if state == "focused" {
                // The only phase that takes focus; `batch.sh` checks Nick is away first and
                // gives focus back after.
                let _ = cx.update_window(window, |_, window, cx| {
                    cx.activate(true);
                    window.activate_window();
                });
                sleep(cx, 1.0).await;
            }
            for (label, still) in [("turning", false), ("still", true)] {
                let _ = cx.update_window(window, |_, window, cx| {
                    cx.set_reduce_motion(still);
                    window.refresh();
                });
                sleep(cx, 1.0).await;
                let active = cx
                    .update_window(window, |_, window, _| window.is_window_active())
                    .unwrap_or(false);
                let timing =
                    |cx: &mut AsyncApp| cx.update(|cx| app.read(cx).turning_root_timing(cx));
                let before = timing(cx);
                let sample = begin();
                sleep(cx, 6.0).await;
                end(&format!("{state}_{label}"), turning, &sample);
                let after = timing(cx);
                eprintln!(
                    "BENCH timing state={state}_{label} active={active} before={before:?} \
                     after={after:?}"
                );
            }
            let _ = cx.update_window(window, |_, window, cx| {
                cx.set_reduce_motion(false);
                window.refresh();
            });
            if state == "focused" {
                // Give focus up at once.
                cx.update(|cx| cx.hide());
                sleep(cx, 1.0).await;
                let after = cx.update(|cx| app.read(cx).turning_root_timing(cx));
                eprintln!("BENCH timing state=after_focus active=false root={after:?}");
            }
        }

        if has("scroll") {
            let speed: f32 = std::env::var("CONN_BADGE_SCROLL_PX")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(9.0);
            let at = point(px(crate::shell::WORKSPACE_RAIL_WIDTH_PX + 120.0), px(320.0));
            frame_phase(
                cx,
                window,
                "scroll",
                turning,
                5.0,
                Rc::new(move |n, window, cx| {
                    // Down for 0.6 s, then up: `speed` px per event at 120 Hz (9 px: about 1 000 px/s).
                    let dy = if (n / 72) % 2 == 0 { -speed } else { speed };
                    let _ = window.dispatch_event(
                        PlatformInput::Scroll(ScrollEvent {
                            position: at,
                            delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
                            modifiers: Modifiers::default(),
                            touch_phase: TouchPhase::Moved,
                            ..Default::default()
                        }),
                        cx,
                    );
                }),
            )
            .await;
        }

        if has("resize") {
            frame_phase(
                cx,
                window,
                "resize",
                turning,
                3.0,
                Rc::new(move |n, window, _| {
                    let t = n as f32 / 60.0;
                    window.resize(size(px(w + 120.0 * t.sin()), px(h + 60.0 * t.cos())));
                }),
            )
            .await;
            let _ = cx.update_window(window, |_, window, _| window.resize(size(px(w), px(h))));
            sleep(cx, 0.5).await;
        }

        if has("collapse") {
            let app2 = app.clone();
            frame_phase(
                cx,
                window,
                "collapse",
                turning,
                3.0,
                Rc::new(move |n, _, cx| {
                    if n % 40 == 0 {
                        app2.update(cx, |app, cx| app.toggle_sidebar(cx));
                    }
                }),
            )
            .await;
            let open = cx.update(|cx| app.read(cx).sidebar_open_for_bench());
            if !open {
                cx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
            }
            sleep(cx, 0.5).await;
        }

        if has("reflow") {
            let app2 = app.clone();
            frame_phase(
                cx,
                window,
                "reflow",
                turning,
                3.0,
                Rc::new(move |n, _, cx| {
                    if n % 30 == 0 {
                        let newer = (n / 30) as usize + 1;
                        app2.update(cx, |app, cx| {
                            app.set_shell(
                                crate::fixture::badge_bench_shell(ROWS, turning, newer),
                                cx,
                            );
                        });
                    }
                }),
            )
            .await;
        }

        if let Ok(secs) = std::env::var("CONN_BADGE_HOLD").map(|v| v.parse::<f64>().unwrap_or(0.0))
        {
            sleep(cx, secs).await;
        }
        eprintln!("BENCH done");
        cx.update(|cx| cx.quit());
    })
    .detach();
}

/// With `CONN_BADGE_REF`, GPUI paints a magenta box 2 pt around a turning slot, for the capture
/// helper to check the glyph against.
pub(crate) fn paint_reference(bounds: Bounds<gpui_kit::Pixels>, window: &mut Window) {
    static REF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *REF.get_or_init(|| std::env::var_os("CONN_BADGE_REF").is_some()) {
        window.paint_quad(gpui_kit::outline(
            bounds.dilate(px(2.0)),
            gpui_kit::rgb(0x00ff_00ff),
            gpui_kit::BorderStyle::Solid,
        ));
    }
}
