//! Starts Chromium the first time something needs it: a Browser tab, an agent's page, or an
//! embedded document. Until then no Chromium helper process runs; the GPU, network and storage
//! helpers it starts cost 93–250 MB with no tab open.
//!
//! The file work that can be done ahead stays at launch, on a background thread: the first-run
//! download and building the helper apps ([`prepare_after_launch`]). Mapping the 1.3 GB framework
//! and starting CEF wait for the first use ([`begin`]). The main thread only runs what CEF requires
//! of it (`cef_initialize` and the message loop). Tests and `CONN_GPUI_NO_CEF=1` never start it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use conn_web::{EarlyZoneStatus, WebError, WebRuntime, WebRuntimeState};
use gpui_kit::{App, AsyncApp};

static BEGUN: AtomicBool = AtomicBool::new(false);
thread_local! {
    /// Called on the main thread each time a start settles: CEF runs, or the start failed.
    static SETTLED: std::cell::RefCell<Vec<Box<dyn Fn(&mut App)>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}
static FAILURE: Mutex<Option<String>> = Mutex::new(None);
/// Held while the download or the helper apps are being prepared, so the launch preparation and
/// a first use never do that file work at the same time.
static PREPARING: Mutex<()> = Mutex::new(());
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many times something on this thread asked for Chromium ([`begin`]), counted even
    /// though CEF is off in tests, so a test can see which actions would start it.
    static REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether this process must never start CEF.
#[must_use]
pub fn disabled() -> bool {
    conn_ui::in_test() || std::env::var_os("CONN_GPUI_NO_CEF").is_some()
}

/// Why the last start failed before CEF could report a state of its own (helpers, framework).
#[must_use]
pub fn failure() -> Option<String> {
    FAILURE.lock().ok().and_then(|f| f.clone())
}

/// Whether this process can host agent browser tabs: false once its browser cannot run (CEF
/// failed to initialize, or another Conn holds the browser profile). Agents then get no desktop
/// tab from this app, so another app or the server can serve them.
#[must_use]
pub fn hosts_agent_tabs() -> bool {
    WebRuntime::global().unusable().is_none()
}

/// Calls `observer` on the main thread each time a start settles.
pub fn on_settled(observer: impl Fn(&mut App) + 'static) {
    SETTLED.with(|settled| settled.borrow_mut().push(Box::new(observer)));
}

fn notify_settled(cx: &mut AsyncApp) {
    cx.update(|cx| {
        let observers = SETTLED.with(|settled| std::mem::take(&mut *settled.borrow_mut()));
        for observer in &observers {
            observer(cx);
        }
        SETTLED.with(|settled| {
            let mut settled = settled.borrow_mut();
            let added = std::mem::replace(&mut *settled, observers);
            settled.extend(added);
        });
    });
}

/// Whether a warm-up is under way (download, helpers, framework, or the start itself).
#[must_use]
pub fn active() -> bool {
    BEGUN.load(Ordering::Acquire)
}

/// How many times something on this thread asked for Chromium so far.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn requests() -> usize {
    REQUESTS.with(std::cell::Cell::get)
}

/// After launch, does the file work CEF will need on a background thread: the first-run download
/// and the helper apps. Starts no Chromium process and maps no framework. A failure here is only
/// logged: the first use tries again and shows it.
pub fn prepare_after_launch() {
    if disabled() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("conn-web-prepare".into())
        .spawn(|| {
            if let Err(err) = prepare_files() {
                log::debug!("Chromium preparation at launch did not finish: {err}");
            }
        });
    if let Err(err) = spawned {
        log::debug!("could not start the Chromium preparation thread: {err}");
    }
}

/// Starts Chromium for its first user: a Browser tab, an agent's page or an embedded document.
/// Does nothing while a start is under way or CEF is up, and tries again after a failure.
pub fn begin(cx: &mut App) {
    #[cfg(any(test, feature = "test-support"))]
    REQUESTS.with(|requests| requests.set(requests.get() + 1));
    if disabled() {
        return;
    }
    begin_inner(cx);
}

fn begin_inner(cx: &mut App) {
    if BEGUN.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(mut failure) = FAILURE.lock() {
        *failure = None;
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("conn-web-warmup".into())
        .spawn(move || {
            let _ = tx.send(prepare_off_main_thread());
        });
    if let Err(err) = spawned {
        fail(&format!(
            "could not start the Chromium warm-up thread: {err}"
        ));
        return;
    }
    cx.spawn(async move |cx| {
        let prepared = rx.await;
        match prepared {
            Ok(Ok(())) => {
                let started = std::time::Instant::now();
                let result = WebRuntime::global().start();
                log::debug!(
                    "CEF start returned on the main thread after {:?}",
                    started.elapsed()
                );
                if let Err(err) = result {
                    fail(&err.to_string());
                } else {
                    // `cef_initialize` runs from a run-loop timer after `start` returns.
                    let began = std::time::Instant::now();
                    while WebRuntime::global().state() == WebRuntimeState::Starting
                        && began.elapsed() < std::time::Duration::from_secs(60)
                    {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(50))
                            .await;
                    }
                }
            }
            Ok(Err(err)) => fail(&err.to_string()),
            Err(_) => fail("the Chromium warm-up thread ended without a result"),
        }
        notify_settled(cx);
    })
    .detach();
}

/// Download (first run) and helper apps. One caller at a time.
fn prepare_files() -> Result<(), WebError> {
    let _preparing = PREPARING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = WebRuntime::global();
    runtime.ensure_installed(|_| {})?;
    runtime.prepare()
}

/// Verifies that early macOS malloc-zone registration succeeded at `malloc_zones[0]` before
/// allowing background `dlopen("Chromium Embedded Framework")`.
///
/// Refusing here avoids falling back to a racy multi-threaded `dlopen` that can trap with
/// `SIGTRAP` when CEF's Mach-O initializer unregisters `DefaultMallocZone`.
fn verify_background_dlopen_allowed(status: Option<EarlyZoneStatus>) -> Result<(), WebError> {
    if status.is_some_and(EarlyZoneStatus::is_verified_at_slot_zero) {
        return Ok(());
    }
    let detail = match status {
        Some(status) => format!(
            "refusing background CEF dlopen: early malloc-zone registration was not verified at malloc_zones[0] ({status})"
        ),
        None => "refusing background CEF dlopen: register_early_malloc_zone() was never called at startup"
            .to_owned(),
    };
    log::warn!("{detail}");
    Err(WebError::Runtime(detail))
}

/// Download (first run), helper apps and framework mapping: all file work, off the main thread.
fn prepare_off_main_thread() -> Result<(), WebError> {
    prepare_files()?;
    verify_background_dlopen_allowed(conn_web::early_malloc_zone_status())?;
    WebRuntime::global().preload_framework()
}

/// Records a failure the panel shows, and allows a later tab open to try again.
fn fail(why: &str) {
    log::error!("Chromium warm-up failed: {why}");
    if let Ok(mut failure) = FAILURE.lock() {
        *failure = Some(why.to_owned());
    }
    BEGUN.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn tests_never_start_chromium(cx: &mut TestAppContext) {
        assert!(disabled());
        // Not even a direct call starts a warm-up, so nothing downloads or starts CEF in tests.
        cx.update(begin);
        prepare_after_launch();
        assert!(!active());
        assert_eq!(failure(), None);
    }

    #[test]
    fn the_launch_preparation_never_asks_for_chromium() {
        let before = requests();
        prepare_after_launch();
        assert_eq!(
            requests(),
            before,
            "launch prepares files only; Chromium waits for its first use"
        );
    }

    #[test]
    fn background_dlopen_requires_verified_slot_zero_registration() {
        assert!(
            verify_background_dlopen_allowed(Some(EarlyZoneStatus::Registered)).is_ok(),
            "Registered at slot 0 must allow background CEF preload"
        );
        assert!(
            verify_background_dlopen_allowed(Some(EarlyZoneStatus::AlreadyRegisteredAtSlotZero))
                .is_ok(),
            "AlreadyRegisteredAtSlotZero must allow background CEF preload"
        );

        for rejected in [
            None,
            Some(EarlyZoneStatus::NotSingleThreaded),
            Some(EarlyZoneStatus::SlotZeroMismatch),
            Some(EarlyZoneStatus::Failed),
            Some(EarlyZoneStatus::NotApplicable),
        ] {
            let err = verify_background_dlopen_allowed(rejected);
            assert!(
                matches!(err, Err(WebError::Runtime(_))),
                "status {rejected:?} must refuse background CEF dlopen, got {err:?}"
            );
        }
    }
}
