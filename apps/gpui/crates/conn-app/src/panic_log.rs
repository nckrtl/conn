//! Keeps a record of every panic on disk. The default hook prints to stderr only, which is lost
//! when the app runs from the Dock, and a panic that a `catch_unwind` absorbs leaves no `.ips`
//! report either.
//!
//! Each panic appends one entry to `~/Library/Application Support/conn-gpui/crashes/panics.log`
//! (or `<CONN_GPUI_CONFIG_DIR>/crashes/panics.log`; `CONN_GPUI_PANIC_LOG` names the file itself).
//! At 1 MiB the file moves to `panics.log.1`, replacing the previous one, so the two together
//! never pass 2 MiB.
//!
//! A panic inside a panic hook aborts the process, so nothing here may panic: no `unwrap`, no
//! slicing or indexing, no arithmetic that can overflow, and every I/O error is dropped. Should
//! the hook be entered again on a thread that is already inside it, it records nothing and goes
//! straight to the previous hook.

use std::cell::Cell;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Names the log file itself. Tests and one-off runs use it to keep the real log untouched.
const ENV_LOG: &str = "CONN_GPUI_PANIC_LOG";
/// The folder the app's other small files live in, when it is not Application Support.
const ENV_CONFIG_DIR: &str = "CONN_GPUI_CONFIG_DIR";

/// The log rotates before it would pass this size.
const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// One entry is cut to this size, so a huge payload or backtrace cannot fill the log alone.
const MAX_ENTRY_BYTES: usize = 256 * 1024;
/// A panic that repeats (one per frame behind a `catch_unwind`, say) stops being recorded after
/// this many entries: each costs a full backtrace, and the log would hold nothing else.
const MAX_ENTRIES_PER_RUN: usize = 32;

/// The commit `scripts/dev-daily.sh` built from, else the crate version.
const BUILD: &str = match option_env!("CONN_GIT_SHA") {
    Some(sha) if !sha.is_empty() => sha,
    _ => concat!("v", env!("CARGO_PKG_VERSION")),
};

/// Serializes rotation and the append across panicking threads.
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static ENTRIES: AtomicUsize = AtomicUsize::new(0);

/// Records every panic to the log, then runs the hook that was installed before (the default one
/// prints to stderr). Call once at startup.
pub(crate) fn install() {
    // Resolved now: the hook reads no environment.
    let Some(path) = resolve_log_path(
        std::env::var_os(ENV_LOG),
        std::env::var_os(ENV_CONFIG_DIR),
        std::env::var_os("HOME"),
    ) else {
        return;
    };
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(_recording) = Recording::enter() {
            record(&path, info);
        }
        previous(info);
    }));
}

thread_local! {
    /// Set while this thread is inside [`record`]. Const-initialized and without a destructor,
    /// so reading it allocates nothing and works at any point in the thread's life.
    static RECORDING: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as recording a panic until dropped.
struct Recording;

impl Recording {
    /// `None` when this thread is already recording, or its thread-locals are gone.
    fn enter() -> Option<Self> {
        let entered = RECORDING
            .try_with(|recording| !recording.replace(true))
            .unwrap_or(false);
        // Built only on entry: a `Recording` made for a refused entry would clear the flag of
        // the entry that is still active when it dropped.
        if entered { Some(Self) } else { None }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = RECORDING.try_with(|recording| recording.set(false));
    }
}

/// Where the log lives: the explicit file, else under the config folder, else under `home`.
fn resolve_log_path(
    explicit: Option<OsString>,
    config_dir: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    let set = |value: Option<OsString>| value.filter(|value| !value.is_empty());
    if let Some(file) = set(explicit) {
        return Some(PathBuf::from(file));
    }
    let dir = match set(config_dir) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(set(home)?).join("Library/Application Support/conn-gpui"),
    };
    Some(dir.join("crashes").join("panics.log"))
}

fn record(path: &Path, info: &PanicHookInfo<'_>) {
    let seen = ENTRIES.fetch_add(1, Ordering::Relaxed);
    if seen > MAX_ENTRIES_PER_RUN {
        return;
    }
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let pid = std::process::id();
    let entry = if seen == MAX_ENTRIES_PER_RUN {
        format!(
            "{ENTRY_HEADER}\ntime: {}\nbuild: {BUILD}\npid: {pid}\n\
             note: {MAX_ENTRIES_PER_RUN} panics recorded; later ones in this process are not\n\n",
            utc_timestamp(unix_secs),
        )
    } else {
        let thread = std::thread::current();
        let location = info.location().map(ToString::to_string);
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();
        format_entry(&Entry {
            unix_secs,
            build: BUILD,
            pid,
            thread: thread.name().unwrap_or("<unnamed>"),
            location: location.as_deref().unwrap_or("<unknown>"),
            payload: info.payload_as_str().unwrap_or("<non-string payload>"),
            backtrace: &backtrace,
        })
    };
    let _guard = WRITE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = append_bounded(path, &entry, MAX_LOG_BYTES);
}

const ENTRY_HEADER: &str = "==== conn-app panic ====";
const TRUNCATED: &str = "\n[entry truncated]\n\n";

struct Entry<'a> {
    unix_secs: u64,
    build: &'a str,
    pid: u32,
    thread: &'a str,
    location: &'a str,
    payload: &'a str,
    backtrace: &'a str,
}

/// One log entry: a header line, `key: value` lines, then the backtrace and a blank line.
fn format_entry(entry: &Entry<'_>) -> String {
    let mut text = String::new();
    // Writing to a `String` cannot fail.
    let _ = write!(
        text,
        "{ENTRY_HEADER}\ntime: {}\nbuild: {}\npid: {}\nthread: {}\nlocation: {}\npayload: {}\n\
         backtrace:\n{}\n\n",
        utc_timestamp(entry.unix_secs),
        entry.build,
        entry.pid,
        entry.thread,
        entry.location,
        entry.payload,
        entry.backtrace.trim_end(),
    );
    if text.len() > MAX_ENTRY_BYTES {
        let mut end = MAX_ENTRY_BYTES;
        // Index 0 is always a boundary, so this stops before `end` could go below zero.
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(TRUNCATED);
    }
    text
}

/// Appends `entry` to the file at `path`. When that would take the file past `max_bytes`, the
/// file first moves to `<path>.1`, replacing the one there. A file therefore holds at most
/// `max_bytes`, or one entry when that entry alone is larger.
fn append_bounded(path: &Path, entry: &str, max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing = std::fs::metadata(path).map_or(0, |metadata| metadata.len());
    let adding = u64::try_from(entry.len()).unwrap_or(u64::MAX);
    if existing > 0 && existing.saturating_add(adding) > max_bytes {
        // If the move fails nothing is written, so the bound still holds.
        std::fs::rename(path, rotated_path(path))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // A payload can quote what the user typed.
        options.mode(0o600);
    }
    options.open(path)?.write_all(entry.as_bytes())
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// `unix_secs` as `2026-12-03T09:15:42Z`.
fn utc_timestamp(unix_secs: u64) -> String {
    let (year, month, day) = civil_from_days(unix_secs / 86_400);
    let second_of_day = unix_secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second_of_day / 3_600,
        second_of_day % 3_600 / 60,
        second_of_day % 60,
    )
}

/// Year, month and day for a count of days since 1970-01-01 (Howard Hinnant's `civil_from_days`,
/// in unsigned arithmetic, which never goes below zero for days on or after the epoch).
const fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    /// Set for the child process that [`hook_records_a_real_panic`] starts.
    const ENV_CHILD: &str = "CONN_GPUI_PANIC_LOG_TEST_CHILD";
    const CHILD_TEST: &str = "panic_log::tests::child_panics_under_the_hook";
    const CHILD_THREAD: &str = "panic-log-child";

    fn entry<'a>(payload: &'a str, backtrace: &'a str) -> Entry<'a> {
        Entry {
            unix_secs: 1_700_000_000,
            build: "0123456789ab",
            pid: 4242,
            thread: "main",
            location: "crates/conn-app/src/app.rs:10:5",
            payload,
            backtrace,
        }
    }

    #[test]
    fn timestamps_are_utc_calendar_dates() {
        assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(utc_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(utc_timestamp(1_798_761_599), "2026-12-31T23:59:59Z");
        // The hook must not panic whatever the clock says.
        assert!(utc_timestamp(u64::MAX).ends_with('Z'));
    }

    #[test]
    fn entry_lists_every_field_then_the_backtrace() {
        let text = format_entry(&entry("boom", "   0: conn_app::main\n   1: start\n"));
        assert_eq!(
            text,
            "==== conn-app panic ====\n\
             time: 2023-11-14T22:13:20Z\n\
             build: 0123456789ab\n\
             pid: 4242\n\
             thread: main\n\
             location: crates/conn-app/src/app.rs:10:5\n\
             payload: boom\n\
             backtrace:\n   0: conn_app::main\n   1: start\n\n"
        );
    }

    #[test]
    fn oversized_entry_is_cut_on_a_character_boundary() {
        // Two-byte characters, so a cut at a fixed byte count can land inside one.
        let payload = "é".repeat(MAX_ENTRY_BYTES);
        let text = format_entry(&entry(&payload, "   0: frame"));
        assert!(text.len() <= MAX_ENTRY_BYTES + TRUNCATED.len());
        assert!(text.starts_with(ENTRY_HEADER));
        assert!(text.contains("location: crates/conn-app/src/app.rs:10:5\n"));
        assert!(text.ends_with(TRUNCATED));
    }

    #[test]
    fn log_path_prefers_the_explicit_file_then_the_config_folder() {
        let os = |text: &str| Some(OsString::from(text));
        assert_eq!(
            resolve_log_path(os("/tmp/p.log"), os("/cfg"), os("/home/n")),
            Some(PathBuf::from("/tmp/p.log"))
        );
        assert_eq!(
            resolve_log_path(os(""), os("/cfg"), os("/home/n")),
            Some(PathBuf::from("/cfg/crashes/panics.log"))
        );
        assert_eq!(
            resolve_log_path(None, None, os("/home/n")),
            Some(PathBuf::from(
                "/home/n/Library/Application Support/conn-gpui/crashes/panics.log"
            ))
        );
        assert_eq!(resolve_log_path(None, None, None), None);
    }

    #[test]
    fn log_rotates_instead_of_growing_past_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("crashes").join("panics.log");
        let max = 1_000;
        for index in 0..25 {
            let text = format_entry(&entry(&format!("panic number {index}"), "   0: frame"));
            assert!(text.len() < 300, "entries stay small next to the bound");
            append_bounded(&log, &text, max).unwrap();
            assert!(std::fs::metadata(&log).unwrap().len() <= max);
        }
        let current = std::fs::read_to_string(&log).unwrap();
        let rotated = std::fs::read_to_string(rotated_path(&log)).unwrap();
        assert!(current.contains("payload: panic number 24\n"));
        assert!(!current.contains("payload: panic number 0\n"));
        assert!(u64::try_from(rotated.len()).unwrap() <= max);
        // The entry just before the oldest one in the current file is the last one rotated out.
        assert!(rotated.ends_with("backtrace:\n   0: frame\n\n"));
        assert!(current.starts_with(ENTRY_HEADER));
        let mut files: Vec<_> = std::fs::read_dir(log.parent().unwrap())
            .unwrap()
            .map(|file| file.unwrap().file_name())
            .collect();
        files.sort();
        assert_eq!(files, ["panics.log", "panics.log.1"]);
    }

    #[test]
    fn unwritable_log_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-folder");
        std::fs::write(&blocker, "").unwrap();
        assert!(append_bounded(&blocker.join("panics.log"), "entry", MAX_LOG_BYTES).is_err());
    }

    #[test]
    fn a_thread_records_one_panic_at_a_time() {
        let first = Recording::enter();
        assert!(first.is_some(), "a thread outside the hook may record");
        assert!(
            Recording::enter().is_none(),
            "a second entry on the same thread records nothing"
        );
        assert!(
            Recording::enter().is_none(),
            "a refused entry leaves the first one active, so a third is refused too"
        );
        let elsewhere = std::thread::spawn(|| Recording::enter().is_some());
        assert!(
            elsewhere.join().unwrap(),
            "another thread records on its own"
        );
        assert!(
            Recording::enter().is_none(),
            "another thread's entry leaves this thread's active"
        );
        drop(first);
        let again = Recording::enter();
        assert!(
            again.is_some(),
            "leaving the hook lets the thread record again"
        );
        assert!(
            Recording::enter().is_none(),
            "and the new entry is guarded like the first"
        );
    }

    /// With `cargo test --profile dev-daily` this checks the profile the daily app is built with.
    #[test]
    fn catch_unwind_catches_a_panic() {
        let caught = std::panic::catch_unwind(|| panic!("caught on purpose"));
        let payload = caught.expect_err("the panic unwinds into catch_unwind");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"caught on purpose"));
    }

    /// Runs the real hook in a process of its own (the hook is process-wide): this test binary
    /// again, running only [`child_panics_under_the_hook`].
    #[test]
    fn hook_records_a_real_panic() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("crashes").join("panics.log");
        let child = Command::new(std::env::current_exe().unwrap())
            .args([CHILD_TEST, "--exact", "--ignored", "--nocapture"])
            .env(ENV_CHILD, "1")
            .env(ENV_LOG, &log)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "the child catches its panic and passes: {stderr}"
        );
        // The hook installed before ours still prints.
        assert!(stderr.contains("panicked at"), "stderr: {stderr}");
        assert!(stderr.contains("boom 42"), "stderr: {stderr}");

        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.matches(ENTRY_HEADER).count(), 1, "log: {text}");
        let field = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("no `{key}` line in: {text}"))
        };
        let time = field("time: ");
        assert_eq!(time.len(), "2026-12-03T09:15:42Z".len(), "time: {time}");
        assert!(time.ends_with('Z'), "time: {time}");
        assert_eq!(field("build: "), BUILD);
        assert_eq!(field("pid: "), pid.to_string());
        assert_eq!(field("thread: "), CHILD_THREAD);
        assert_eq!(field("payload: "), "boom 42");
        let location = field("location: ");
        let (file, line_and_column) = location.split_once(':').unwrap();
        assert!(file.ends_with("panic_log.rs"), "location: {location}");
        let (line, column) = line_and_column.split_once(':').unwrap();
        assert!(line.parse::<u32>().is_ok(), "location: {location}");
        assert!(column.parse::<u32>().is_ok(), "location: {location}");
        let backtrace = text.split_once("backtrace:\n").unwrap().1;
        assert!(backtrace.contains("0: "), "backtrace: {backtrace}");
        assert!(
            backtrace.contains("child_panics_under_the_hook"),
            "the backtrace names the panicking function: {backtrace}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&log).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "only the user reads the log");
        }
    }

    #[test]
    #[ignore = "the child process of hook_records_a_real_panic"]
    fn child_panics_under_the_hook() {
        if std::env::var_os(ENV_CHILD).is_none() {
            return;
        }
        install();
        let caught = std::thread::Builder::new()
            .name(CHILD_THREAD.to_owned())
            .spawn(|| std::panic::catch_unwind(|| panic!("boom {}", 42)).is_err())
            .unwrap()
            .join();
        assert!(
            matches!(caught, Ok(true)),
            "catch_unwind catches the panic with the hook installed"
        );
    }
}
