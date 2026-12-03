//! End-to-end check that bundled SQLite (the `sqlx` build that `conn-app` ships) works with
//! [`conn_web::register_early_malloc_zone`] active, before and across the CEF `dlopen`.
//!
//! Two failures are covered:
//!
//! 1. Before CEF: every `sqlite3_open` runs `sqlite3Fts5Init`, which resizes a hash table and
//!    reads the new table's size. A slot-0 zone whose `size()` answers 0 crashed there.
//! 2. Across CEF: `PartitionAlloc` takes slot 0 and answers 0 for pointers it did not allocate.
//!    SQLite built with Apple zone malloc then reads size 0 for its own earlier allocations, and
//!    a statement being prepared at that moment never finishes. The root `.cargo/config.toml`
//!    builds SQLite with `SQLITE_WITHOUT_ZONEMALLOC`; this test fails if that flag is lost.
//!
//! Uses `harness = false` so `main()` starts single-threaded, as `conn-app` does. `libtest`
//! would start threads first and the early zone would refuse to register.

use std::path::Path;

use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{ConnectOptions as _, Connection as _};

/// Rows whose body holds `token7`: every 97th row, starting at row 7.
const MATCH_TERM: &str = "token7";

fn must<T, E: std::fmt::Debug>(result: Result<T, E>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{what}: {err:?}"),
    }
}

/// Opens the database the way `conn-app` does: a file, created on first use, on its own
/// `sqlx-sqlite-worker` thread. This is the call that crashed in `sqlite3Fts5Init`.
async fn open(path: &Path) -> SqliteConnection {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    must(options.connect().await, "open SQLite database")
}

async fn execute(conn: &mut SqliteConnection, sql: &'static str) {
    must(sqlx::query(sql).execute(conn).await, sql);
}

async fn insert_rows(conn: &mut SqliteConnection, rows: std::ops::Range<u32>) {
    execute(conn, "BEGIN").await;
    for row in rows {
        let body = format!("row {row} lorem ipsum dolor sit amet token{}", row % 97);
        must(
            sqlx::query("INSERT INTO docs(title, body) VALUES (?1, ?2)")
                .bind("title")
                .bind(body)
                .execute(&mut *conn)
                .await,
            "insert FTS5 row",
        );
    }
    execute(conn, "COMMIT").await;
}

async fn count_matches(conn: &mut SqliteConnection) -> i64 {
    must(
        sqlx::query_scalar("SELECT count(*) FROM docs WHERE docs MATCH ?1")
            .bind(MATCH_TERM)
            .fetch_one(conn)
            .await,
        "FTS5 MATCH query",
    )
}

/// The number of rows in `0..rows` that hold [`MATCH_TERM`].
fn expected_matches(rows: u32) -> i64 {
    must(
        i64::try_from((0..rows).filter(|row| row % 97 == 7).count()),
        "row count fits in i64",
    )
}

async fn run() {
    let dir = must(tempfile::tempdir(), "create temporary directory");
    let path = dir.path().join("threads.sqlite");

    let mut conn = open(&path).await;
    execute(
        &mut conn,
        "CREATE VIRTUAL TABLE docs USING fts5(title, body)",
    )
    .await;
    insert_rows(&mut conn, 0..2000).await;
    assert_eq!(
        count_matches(&mut conn).await,
        expected_matches(2000),
        "FTS5 must index every row inserted before CEF loads"
    );

    #[cfg(target_os = "macos")]
    mac::load_cef_under_sqlite_load(&path).await;

    // The connection opened before CEF keeps working: more inserts grow and merge the FTS5
    // structures it allocated earlier.
    insert_rows(&mut conn, 2000..6000).await;
    execute(&mut conn, "INSERT INTO docs(docs) VALUES ('optimize')").await;
    execute(
        &mut conn,
        "INSERT INTO docs(docs) VALUES ('integrity-check')",
    )
    .await;
    assert_eq!(
        count_matches(&mut conn).await,
        expected_matches(6000),
        "FTS5 must stay consistent on a connection opened before CEF loaded"
    );

    let mut second = open(&path).await;
    assert_eq!(
        count_matches(&mut second).await,
        expected_matches(6000),
        "a connection opened after CEF loaded must read the same index"
    );
    must(second.close().await, "close second connection");
    must(conn.close().await, "close first connection");
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::path::Path;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::Duration;

    use conn_web::{EarlyZoneStatus, WebRuntime};
    use sqlx::{AssertSqlSafe, Connection as _};

    use super::{execute, must, open};

    const KERN_SUCCESS: c_int = 0;
    const PARTITION_ALLOC_ZONE_NAME: &str = "PartitionAlloc";
    const REQUIRE_CEF_STRESS_ENV: &str = "CONN_REQUIRE_CEF_STRESS";
    const PREPARE_WORKERS: usize = 5;
    const OPEN_WORKERS: usize = 3;
    const BLOCK_BYTES: u64 = 200;
    const GROWN_BYTES: u64 = 100_000;

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        fn malloc_get_all_zones(
            task: c_uint,
            reader: *const c_void,
            addresses: *mut *mut usize,
            count: *mut c_uint,
        ) -> c_int;
        fn malloc_get_zone_name(zone: *mut c_void) -> *const c_char;

        // Bundled SQLite, linked through `sqlx`.
        fn sqlite3_malloc64(bytes: u64) -> *mut c_void;
        fn sqlite3_realloc64(ptr: *mut c_void, bytes: u64) -> *mut c_void;
        fn sqlite3_msize(ptr: *mut c_void) -> u64;
        fn sqlite3_free(ptr: *mut c_void);
    }

    pub(super) fn register_early_zone() {
        assert_eq!(
            conn_web::register_early_malloc_zone(),
            EarlyZoneStatus::Registered,
            "the early malloc zone must register at slot 0 before any thread starts"
        );
    }

    fn slot_zero_zone_name() -> Option<String> {
        let mut addrs: *mut usize = ptr::null_mut();
        let mut count: c_uint = 0;
        // SAFETY: A null `reader` reads the zones of the current task into libmalloc's array.
        let kr = unsafe {
            malloc_get_all_zones(mach_task_self_, ptr::null(), &raw mut addrs, &raw mut count)
        };
        assert_eq!(kr, KERN_SUCCESS, "malloc_get_all_zones should succeed");
        assert!(
            !addrs.is_null() && count > 0,
            "expected at least one malloc zone"
        );
        // SAFETY: `count > 0`, so the first entry is a registered `malloc_zone_t *`.
        let name = unsafe { malloc_get_zone_name(*addrs as *mut c_void) };
        if name.is_null() {
            return None;
        }
        // SAFETY: A non-null zone name from libmalloc is a NUL-terminated C string.
        Some(
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// A statement with thousands of VDBE instructions. Preparing it grows the instruction
    /// array with `realloc` many times, so a prepare is very likely in flight during the swap.
    fn wide_select() -> String {
        let mut sql = String::from("SELECT a");
        for term in 0..1500 {
            sql.push_str(&format!(", a + b * {term}"));
        }
        sql.push_str(" FROM t WHERE c > 1");
        sql
    }

    fn require_cef() -> bool {
        std::env::var(REQUIRE_CEF_STRESS_ENV)
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    }

    /// Loads CEF on a background thread while SQLite workers prepare statements and open
    /// databases, then checks that SQLite still knows the size of what it allocated earlier.
    pub(super) async fn load_cef_under_sqlite_load(path: &Path) {
        if !WebRuntime::global().is_installed() {
            assert!(
                !require_cef(),
                "{REQUIRE_CEF_STRESS_ENV}=1 is set, but pinned CEF ({}) is not installed locally",
                conn_web::CEF_VERSION
            );
            eprintln!("sqlite_across_cef: CEF is not installed locally; skipping the dlopen phase");
            return;
        }

        // SAFETY: `sqlite3_malloc64` returns a block of at least `BLOCK_BYTES` bytes or null.
        let (kept, grown) = unsafe { (sqlite3_malloc64(BLOCK_BYTES), sqlite3_malloc64(64)) };
        assert!(
            !kept.is_null() && !grown.is_null(),
            "sqlite3_malloc64 should succeed before CEF loads"
        );
        // SAFETY: `grown` is a live block of 64 bytes; `kept` is a live SQLite block.
        let kept_size = unsafe {
            ptr::write_bytes(grown.cast::<u8>(), 0x5A, 64);
            sqlite3_msize(kept)
        };
        assert!(
            kept_size >= BLOCK_BYTES,
            "SQLite must know the size of a live block before CEF loads (got {kept_size})"
        );

        let stop = Arc::new(AtomicBool::new(false));
        let iterations = Arc::new(AtomicU32::new(0));
        let sql = wide_select();
        let mut workers = Vec::with_capacity(PREPARE_WORKERS + OPEN_WORKERS);
        for worker in 0..PREPARE_WORKERS {
            let stress_path = path.with_file_name(format!("prepare-{worker}.sqlite"));
            let mut conn = open(&stress_path).await;
            execute(&mut conn, "CREATE TABLE t(a, b, c)").await;
            let (stop, iterations, sql) = (stop.clone(), iterations.clone(), sql.clone());
            workers.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    // Not persistent, so every round prepares the statement again.
                    must(
                        sqlx::query(AssertSqlSafe(sql.clone()))
                            .persistent(false)
                            .execute(&mut conn)
                            .await,
                        "prepare and run the wide statement",
                    );
                    iterations.fetch_add(1, Ordering::Relaxed);
                }
                must(conn.close().await, "close prepare worker connection");
            }));
        }
        for worker in 0..OPEN_WORKERS {
            let stress_path = path.with_file_name(format!("open-{worker}.sqlite"));
            let (stop, iterations) = (stop.clone(), iterations.clone());
            workers.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let conn = open(&stress_path).await;
                    must(conn.close().await, "close open worker connection");
                    iterations.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
        let before_load = iterations.load(Ordering::Relaxed);
        assert!(
            before_load > 0,
            "SQLite workers should be running before CEF loads"
        );

        // A background thread, as `conn-app`'s `conn-web-warmup` does.
        let loaded = tokio::task::spawn_blocking(|| WebRuntime::global().preload_framework()).await;
        assert!(
            matches!(loaded, Ok(Ok(()))),
            "preload_framework() should succeed while SQLite is busy: {loaded:?}"
        );
        assert_eq!(
            slot_zero_zone_name().as_deref(),
            Some(PARTITION_ALLOC_ZONE_NAME),
            "CEF should install PartitionAlloc at malloc_zones[0]"
        );

        tokio::time::sleep(Duration::from_millis(200)).await;
        stop.store(true, Ordering::Relaxed);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        for (index, worker) in workers.into_iter().enumerate() {
            match tokio::time::timeout_at(deadline, worker).await {
                Ok(joined) => must(joined, "SQLite worker task"),
                Err(_) => {
                    // The worker's SQLite thread spins forever, so unwinding would not end
                    // the process.
                    eprintln!(
                        "sqlite_across_cef: SQLite worker {index} did not finish within 30s of the CEF dlopen; SQLite read size 0 for an allocation made before PartitionAlloc took malloc_zones[0]"
                    );
                    std::process::exit(1);
                }
            }
        }
        assert!(
            iterations.load(Ordering::Relaxed) > before_load,
            "SQLite workers should keep making progress after CEF loads"
        );

        // SAFETY: `kept` and `grown` are live SQLite blocks allocated above; `grown` is
        // replaced by the pointer `sqlite3_realloc64` returns and both are freed once.
        unsafe {
            assert_eq!(
                sqlite3_msize(kept),
                kept_size,
                "SQLite must still know the size of a block allocated before CEF loaded; 0 means bundled SQLite was built with Apple zone malloc (LIBSQLITE3_FLAGS=-DSQLITE_WITHOUT_ZONEMALLOC from the root .cargo/config.toml was lost)"
            );
            let grown = sqlite3_realloc64(grown, GROWN_BYTES);
            assert!(
                !grown.is_null(),
                "sqlite3_realloc64 of a pre-CEF block should succeed"
            );
            assert_eq!(
                *grown.cast::<u8>().add(63),
                0x5A,
                "sqlite3_realloc64 should preserve a pre-CEF block's contents"
            );
            assert!(
                sqlite3_msize(grown) >= GROWN_BYTES,
                "SQLite must know the size of a pre-CEF block it grew after CEF loaded"
            );
            sqlite3_free(grown);
            sqlite3_free(kept);
        }
    }
}

fn main() {
    // Before the Tokio runtime: registration only succeeds while the process has one thread.
    #[cfg(target_os = "macos")]
    mac::register_early_zone();

    let runtime = must(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build(),
        "build Tokio runtime",
    );
    runtime.block_on(run());
}
