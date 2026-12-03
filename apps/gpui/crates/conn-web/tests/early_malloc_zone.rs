//! End-to-end macOS verification of [`conn_web::register_early_malloc_zone`].
//!
//! Uses `harness = false` so `main()` starts single-threaded (matching `conn-app`),
//! without `libtest`'s worker thread pool racing zone registration or sharing a process
//! with other tests after `dlopen("Chromium Embedded Framework")`.

#[cfg(target_os = "macos")]
mod mac_test {
    use conn_web::{EarlyZoneStatus, WebError, WebRuntime, WebRuntimeState};
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    const KERN_SUCCESS: c_int = 0;
    const DELEGATING_ZONE_NAME: &str = "DelegatingDefaultZoneForPartitionAlloc";
    const DEFAULT_ZONE_NAME: &str = "DefaultMallocZone";
    const PURGEABLE_ZONE_NAME: &str = "DefaultPurgeableMallocZone";
    const PARTITION_ALLOC_ZONE_NAME: &str = "PartitionAlloc";
    const SUBTEST_ENV: &str = "CONN_EARLY_ZONE_SUBTEST";
    const REQUIRE_CEF_STRESS_ENV: &str = "CONN_REQUIRE_CEF_STRESS";

    #[repr(C)]
    struct MallocStatistics {
        blocks_in_use: c_uint,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }

    /// Layout prefix of macOS `malloc_zone_t` (`<malloc/malloc.h>`) up through
    /// `claimed_address` (version >= 10).
    #[repr(C)]
    struct MallocZonePrefix {
        reserved1: *mut c_void,
        reserved2: *mut c_void,
        size: Option<unsafe extern "C" fn(*mut c_void, *const c_void) -> usize>,
        malloc: Option<unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void>,
        calloc: Option<unsafe extern "C" fn(*mut c_void, usize, usize) -> *mut c_void>,
        valloc: Option<unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void>,
        free: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
        realloc: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void>,
        destroy: Option<unsafe extern "C" fn(*mut c_void)>,
        zone_name: *const c_char,
        batch_malloc:
            Option<unsafe extern "C" fn(*mut c_void, usize, *mut *mut c_void, c_uint) -> c_uint>,
        batch_free: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void, c_uint)>,
        introspect: *mut c_void,
        version: c_uint,
        memalign: Option<unsafe extern "C" fn(*mut c_void, usize, usize) -> *mut c_void>,
        free_definite_size: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize)>,
        pressure_relief: Option<unsafe extern "C" fn(*mut c_void, usize) -> usize>,
        claimed_address: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    }

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        fn task_threads(
            target_task: c_uint,
            act_list: *mut *mut c_uint,
            act_list_cnt: *mut c_uint,
        ) -> c_int;
        fn mach_port_deallocate(task: c_uint, name: c_uint) -> c_int;
        fn vm_deallocate(target_task: c_uint, address: usize, size: usize) -> c_int;
        fn malloc_default_zone() -> *mut c_void;
        fn malloc_default_purgeable_zone() -> *mut c_void;
        fn malloc_zone_from_ptr(ptr: *const c_void) -> *mut c_void;
        fn malloc_zone_register(zone: *mut c_void);
        fn malloc_zone_unregister(zone: *mut c_void);
        fn malloc_get_all_zones(
            task: c_uint,
            reader: *const c_void,
            addresses: *mut *mut usize,
            count: *mut c_uint,
        ) -> c_int;
        fn malloc_get_zone_name(zone: *mut c_void) -> *const c_char;
        fn malloc_size(ptr: *const c_void) -> usize;
        fn malloc_good_size(size: usize) -> usize;
        fn malloc_zone_malloc(zone: *mut c_void, size: usize) -> *mut c_void;
        fn malloc_zone_calloc(zone: *mut c_void, num_items: usize, size: usize) -> *mut c_void;
        fn malloc_zone_valloc(zone: *mut c_void, size: usize) -> *mut c_void;
        fn malloc_zone_realloc(zone: *mut c_void, ptr: *mut c_void, size: usize) -> *mut c_void;
        fn malloc_zone_memalign(zone: *mut c_void, alignment: usize, size: usize) -> *mut c_void;
        fn malloc_zone_free(zone: *mut c_void, ptr: *mut c_void);
        fn malloc_zone_batch_malloc(
            zone: *mut c_void,
            size: usize,
            results: *mut *mut c_void,
            num_requested: c_uint,
        ) -> c_uint;
        fn malloc_zone_batch_free(zone: *mut c_void, to_be_freed: *mut *mut c_void, num: c_uint);
        fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize) -> usize;
        fn malloc_zone_check(zone: *mut c_void) -> c_int;
        fn malloc_zone_statistics(zone: *mut c_void, stats: *mut MallocStatistics);
    }

    fn current_thread_count() -> u32 {
        let mut threads: *mut c_uint = ptr::null_mut();
        let mut count: c_uint = 0;
        // SAFETY: `task_threads` writes the thread port array pointer and count for `mach_task_self_`.
        let kr = unsafe { task_threads(mach_task_self_, &raw mut threads, &raw mut count) };
        assert_eq!(kr, KERN_SUCCESS, "task_threads should succeed");
        if !threads.is_null() {
            for idx in 0..(count as usize) {
                // SAFETY: Each element in `threads[0..count]` is a Mach thread port right.
                let _ = unsafe { mach_port_deallocate(mach_task_self_, *threads.add(idx)) };
            }
            // SAFETY: `threads` was allocated by `task_threads` with `count * size_of::<c_uint>()` bytes.
            let _ = unsafe {
                vm_deallocate(
                    mach_task_self_,
                    threads as usize,
                    (count as usize) * std::mem::size_of::<c_uint>(),
                )
            };
        }
        count
    }

    fn snapshot_zones() -> Vec<(usize, Option<String>)> {
        let mut addrs: *mut usize = ptr::null_mut();
        let mut count: c_uint = 0;
        // SAFETY: Passing null `reader` reads zones in the current task into libmalloc's array.
        let kr = unsafe {
            malloc_get_all_zones(mach_task_self_, ptr::null(), &raw mut addrs, &raw mut count)
        };
        assert_eq!(kr, KERN_SUCCESS, "malloc_get_all_zones should succeed");
        assert!(
            !addrs.is_null() && count > 0,
            "expected at least one malloc zone"
        );

        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..(count as usize) {
            // SAFETY: `idx < count`, so `addrs.add(idx)` is within the returned zone list.
            let zone_addr = unsafe { *addrs.add(idx) };
            // SAFETY: `zone_addr` is a registered `malloc_zone_t *` in this process.
            let name_ptr = unsafe { malloc_get_zone_name(zone_addr as *mut c_void) };
            let name = if name_ptr.is_null() {
                None
            } else {
                // SAFETY: Non-null zone name returned by libmalloc is a NUL-terminated C string.
                Some(
                    unsafe { CStr::from_ptr(name_ptr) }
                        .to_string_lossy()
                        .into_owned(),
                )
            };
            out.push((zone_addr, name));
        }
        out
    }

    /// Calls `zone->size(zone, ptr)` directly, as bundled SQLite's zone-malloc build does with
    /// `malloc_default_zone()`. Unlike `malloc_size`, this asks one zone and walks no others.
    ///
    /// # Safety
    ///
    /// `zone` must point to a live `malloc_zone_t`.
    unsafe fn zone_size(zone: *mut c_void, ptr: *const c_void) -> usize {
        // SAFETY: The caller guarantees `zone` is a live `malloc_zone_t`.
        let prefix = unsafe { &*zone.cast::<MallocZonePrefix>() };
        let Some(size_fn) = prefix.size else {
            panic!("malloc zone must provide a size callback");
        };
        // SAFETY: `size` accepts any address and reports 0 for one the zone does not own.
        unsafe { size_fn(zone, ptr) }
    }

    fn exercise_allocator_callbacks(delegating_zone_addr: usize, original_default_zone: usize) {
        let delegating_zone = delegating_zone_addr as *mut c_void;

        // Standard libc malloc / realloc / calloc / valloc / posix_memalign / free.
        // SAFETY: Standard libc allocation and deallocation with non-null checks.
        unsafe {
            let p = libc::malloc(128);
            assert!(!p.is_null(), "malloc(128) should return non-null");
            ptr::write_bytes(p.cast::<u8>(), 0xAB, 128);
            assert!(malloc_size(p) >= 128, "malloc_size should be >= 128");
            assert_eq!(
                malloc_zone_from_ptr(p),
                malloc_default_zone(),
                "malloc_zone_from_ptr must report the default zone while the delegating zone claims the pointer at slot 0"
            );
            assert!(
                zone_size(original_default_zone as *mut c_void, p) >= 128,
                "the real DefaultMallocZone must own the allocation"
            );
            let p2 = libc::realloc(p, 512);
            assert!(!p2.is_null(), "realloc(512) should return non-null");
            assert_eq!(*p2.cast::<u8>(), 0xAB, "realloc should preserve contents");
            libc::free(p2);

            let c = libc::calloc(16, 24);
            assert!(!c.is_null(), "calloc should return non-null");
            let slice = std::slice::from_raw_parts(c.cast::<u8>(), 16 * 24);
            assert!(
                slice.iter().all(|&b| b == 0),
                "calloc memory must be zero-initialized"
            );
            libc::free(c);

            let mut aligned: *mut c_void = ptr::null_mut();
            assert_eq!(
                libc::posix_memalign(&raw mut aligned, 256, 512),
                0,
                "posix_memalign(256, 512) should succeed"
            );
            assert!(!aligned.is_null(), "posix_memalign should return non-null");
            assert_eq!(
                (aligned as usize) % 256,
                0,
                "posix_memalign result must be 256-byte aligned"
            );
            libc::free(aligned);

            let v = malloc_zone_valloc(delegating_zone, 4096);
            assert!(!v.is_null(), "malloc_zone_valloc should return non-null");
            assert_eq!((v as usize) % 4096, 0, "valloc result must be page-aligned");
            malloc_zone_free(delegating_zone, v);
        }

        // Direct zone callbacks through the delegating zone. Ownership queries (`size`,
        // `claimed_address`) answer for the real zone; `pressure_relief() == 0` avoids relieving
        // the real zone twice.
        // SAFETY: `delegating_zone` is registered at `malloc_zones[0]` for the lifetime of the test.
        unsafe {
            let m = malloc_zone_malloc(delegating_zone, 96);
            assert!(!m.is_null(), "malloc_zone_malloc should return non-null");
            let actual_size = malloc_size(m);
            assert!(actual_size >= 96, "allocated block size should be >= 96");

            let prefix = &*delegating_zone.cast::<MallocZonePrefix>();
            assert!(
                zone_size(delegating_zone, m) >= 96,
                "delegating zone size() must report the real size: a direct default-zone caller such as bundled SQLite reads slot 0 only"
            );
            assert_eq!(
                zone_size(delegating_zone, ptr::null()),
                0,
                "delegating zone size() must report 0 for a pointer the real zone does not own"
            );
            assert_eq!(
                malloc_zone_from_ptr(m),
                malloc_default_zone(),
                "malloc_zone_from_ptr(m) must report the default zone"
            );

            assert!(
                prefix.version >= 6,
                "delegating zone version ({}) should support free_definite_size",
                prefix.version
            );
            if prefix.version >= 8 {
                assert_eq!(
                    malloc_zone_pressure_relief(delegating_zone, 4096),
                    0,
                    "delegating zone pressure_relief() must return 0 to avoid double-relief"
                );
            }
            if prefix.version >= 10 {
                let Some(claimed_fn) = prefix.claimed_address else {
                    panic!(
                        "delegating zone (version={}) must install non-null claimed_address callback",
                        prefix.version
                    );
                };
                assert_ne!(
                    claimed_fn(delegating_zone, m),
                    0,
                    "delegating zone claimed_address() must claim a live DefaultMallocZone allocation"
                );
            }

            if let Some(free_def) = prefix.free_definite_size {
                free_def(delegating_zone, m, actual_size);
            } else {
                malloc_zone_free(delegating_zone, m);
            }

            let c = malloc_zone_calloc(delegating_zone, 8, 32);
            assert!(!c.is_null(), "malloc_zone_calloc should return non-null");
            let r = malloc_zone_realloc(delegating_zone, c, 512);
            assert!(!r.is_null(), "malloc_zone_realloc should return non-null");
            malloc_zone_free(delegating_zone, r);

            let ma = malloc_zone_memalign(delegating_zone, 128, 384);
            assert!(!ma.is_null(), "malloc_zone_memalign should return non-null");
            assert_eq!(
                (ma as usize) % 128,
                0,
                "malloc_zone_memalign result must be 128-byte aligned"
            );
            malloc_zone_free(delegating_zone, ma);

            let mut batch = [ptr::null_mut::<c_void>(); 8];
            let got = malloc_zone_batch_malloc(delegating_zone, 64, batch.as_mut_ptr(), 8);
            if got > 0 {
                malloc_zone_batch_free(delegating_zone, batch.as_mut_ptr(), got);
            }

            // The exact calls bundled SQLite's zone-malloc build makes (`sqlite3MemMalloc`,
            // `sqlite3MemSize`, `sqlite3MemRealloc`, `sqlite3MemFree`). `malloc_default_zone()`
            // dispatches straight to `malloc_zones[0]`; a 0 from `size` here crashed
            // `sqlite3Fts5Init` on every `sqlite3_open`.
            let default_zone = malloc_default_zone();
            let dp = malloc_zone_malloc(default_zone, 64);
            assert!(
                !dp.is_null(),
                "malloc_zone_malloc(malloc_default_zone()) should succeed"
            );
            assert!(
                zone_size(default_zone, dp) >= 64,
                "malloc_default_zone()->size() must report the real size before CEF loads"
            );
            assert!(
                zone_size(delegating_zone, dp) >= 64,
                "delegating zone size() must report the real size before CEF loads"
            );
            assert!(
                malloc_size(dp) >= 64,
                "malloc_size should be >= 64 for a default-zone allocation"
            );
            let dp = malloc_zone_realloc(default_zone, dp, 4096);
            assert!(
                !dp.is_null(),
                "malloc_zone_realloc(malloc_default_zone()) should succeed"
            );
            assert!(
                zone_size(default_zone, dp) >= 4096,
                "malloc_default_zone()->size() must report the grown size before CEF loads"
            );
            malloc_zone_free(default_zone, dp);

            assert!(
                malloc_good_size(100) >= 100,
                "malloc_good_size(100) should be >= 100"
            );
            assert_ne!(
                malloc_zone_check(ptr::null_mut()),
                0,
                "malloc_zone_check(NULL) should succeed"
            );
            let mut stats = MallocStatistics {
                blocks_in_use: 0,
                size_in_use: 0,
                max_size_in_use: 0,
                size_allocated: 0,
            };
            malloc_zone_statistics(ptr::null_mut(), &raw mut stats);
            assert!(
                stats.blocks_in_use > 0,
                "malloc_zone_statistics(NULL) should report live allocations"
            );
        }
    }

    fn verify_fork_safety() {
        // SAFETY: Process is still single-threaded here; child immediately allocates, frees, and `_exit`s.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork() should succeed");
        if pid == 0 {
            // SAFETY: Simple malloc/free + `_exit` inside single-threaded fork child.
            unsafe {
                let p = libc::malloc(256);
                if p.is_null() {
                    libc::_exit(2);
                }
                libc::free(p);
                libc::_exit(0);
            }
        }
        let mut status: c_int = 0;
        // SAFETY: Waiting on the child PID we just forked.
        let waited = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(waited, pid, "waitpid should collect forked child");
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "forked child should exit 0 without deadlocking in _malloc_fork_prepare (status={status})"
        );
    }

    fn stress_concurrent_dlopen_cef(
        original_default_zone: usize,
        default_zone_index_before: usize,
    ) {
        let require_stress = std::env::var(REQUIRE_CEF_STRESS_ENV)
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        let runtime = WebRuntime::global();
        if !runtime.is_installed() {
            assert!(
                !require_stress,
                "{REQUIRE_CEF_STRESS_ENV}=1 is set, but pinned CEF ({}) is not installed locally",
                conn_web::CEF_VERSION
            );
            eprintln!(
                "early_malloc_zone: CEF is not installed locally; skipping live dlopen stress phase"
            );
            return;
        }

        // Pre-CEF allocations made the way bundled SQLite's zone-malloc build makes them,
        // queried, grown and freed through `malloc_default_zone()` after `dlopen(CEF)`.
        const DIRECT_ZONE_BYTES: usize = 128;
        let mut direct_zone_ptrs = [ptr::null_mut::<c_void>(); 3];
        for slot in &mut direct_zone_ptrs {
            // SAFETY: `malloc_default_zone()` is always a valid zone; the block is written
            // within its requested size.
            unsafe {
                let default_zone = malloc_default_zone();
                let p = malloc_zone_malloc(default_zone, DIRECT_ZONE_BYTES);
                assert!(
                    !p.is_null(),
                    "pre-CEF default-zone allocation should succeed"
                );
                ptr::write_bytes(p.cast::<u8>(), 0xA5, DIRECT_ZONE_BYTES);
                assert!(
                    zone_size(default_zone, p) >= DIRECT_ZONE_BYTES,
                    "malloc_default_zone()->size() must report the real size before CEF loads"
                );
                *slot = p;
            }
        }

        // Pre-CEF allocations to be freed both during and after `dlopen(CEF)`.
        let mut pre_cef_after: Vec<usize> = Vec::with_capacity(256);
        for i in 0..256_usize {
            let sz = 32 + i * 32;
            // SAFETY: Valid allocation of `sz` bytes.
            let p = unsafe { libc::malloc(sz) };
            assert!(!p.is_null(), "pre-CEF allocation should succeed");
            // SAFETY: `p` is valid for `sz` bytes.
            unsafe { ptr::write_bytes(p.cast::<u8>(), 0x5A, sz) };
            pre_cef_after.push(p as usize);
        }

        const WORKERS: usize = 8;
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(WORKERS + 1));

        let mut handles = Vec::with_capacity(WORKERS);
        for worker_id in 0..WORKERS {
            let stop = Arc::clone(&stop);
            let ready = Arc::clone(&ready);
            // Seed each worker with pre-CEF allocations that it will free right across `dlopen`.
            let mut seed_ptrs = Vec::with_capacity(64);
            for slot in 0..64_usize {
                let sz = 24 + ((worker_id * 31 + slot * 97) % 4096);
                // SAFETY: Valid allocation of `sz` bytes.
                let p = unsafe { libc::malloc(sz) };
                assert!(!p.is_null(), "worker seed allocation should succeed");
                seed_ptrs.push(p as usize);
            }

            let handle = thread::Builder::new()
                .name(format!("malloc-stress-{worker_id}"))
                .spawn(move || {
                    let mut slots = seed_ptrs;
                    let mut idx = 0_usize;
                    ready.wait();
                    while !stop.load(Ordering::Relaxed) {
                        let old = slots[idx] as *mut c_void;
                        // SAFETY: `old` came from `malloc`/`calloc`/`realloc`.
                        unsafe { libc::free(old) };
                        let sz = 16 + ((idx * 137 + worker_id * 19) % 8192);
                        // SAFETY: Valid non-zero allocation size.
                        let next = unsafe {
                            if idx.is_multiple_of(3) {
                                libc::calloc(1, sz)
                            } else {
                                let p = libc::malloc(sz);
                                if !p.is_null() && idx.is_multiple_of(5) {
                                    libc::realloc(p, sz + 64)
                                } else {
                                    p
                                }
                            }
                        };
                        assert!(!next.is_null(), "worker allocation should succeed");
                        // SAFETY: `next` has at least `sz` writable bytes.
                        unsafe { ptr::write_bytes(next.cast::<u8>(), (idx & 0xFF) as u8, 16) };
                        slots[idx] = next as usize;
                        idx = (idx + 1) % slots.len();
                    }
                    for addr in slots {
                        // SAFETY: Each slot holds a live allocation.
                        unsafe { libc::free(addr as *mut c_void) };
                    }
                });
            let Ok(handle) = handle else {
                panic!("failed to spawn malloc stress worker thread");
            };
            handles.push(handle);
        }

        // Wait until all 8 workers are actively hammering malloc/free.
        ready.wait();
        thread::sleep(Duration::from_millis(10));

        // Load CEF on a background thread, matching `conn-app`'s `conn-web-warmup`.
        let loader = thread::Builder::new()
            .name("conn-web-warmup-test".into())
            .spawn(move || WebRuntime::global().preload_framework());
        let Ok(loader) = loader else {
            panic!("failed to spawn CEF warmup thread");
        };
        let load_result = loader.join();
        assert!(
            matches!(load_result, Ok(Ok(()))),
            "WebRuntime::preload_framework() should succeed under concurrent malloc/free: {load_result:?}"
        );

        // Keep workers hammering briefly after `dlopen` so PartitionAlloc + fallback frees both run.
        thread::sleep(Duration::from_millis(25));
        stop.store(true, Ordering::Relaxed);
        for handle in handles {
            assert!(
                handle.join().is_ok(),
                "malloc stress worker thread should exit cleanly"
            );
        }

        // Calling register_early_malloc_zone() again after CEF loaded must remain a no-op
        // and preserve the original verified status.
        assert_eq!(
            conn_web::register_early_malloc_zone(),
            EarlyZoneStatus::Registered,
            "repeated register_early_malloc_zone() after CEF load must stay idempotent"
        );

        let zones_after = snapshot_zones();
        assert_eq!(
            zones_after[0].1.as_deref(),
            Some(PARTITION_ALLOC_ZONE_NAME),
            "CEF should install PartitionAlloc at malloc_zones[0]: {zones_after:?}"
        );
        assert!(
            zones_after
                .iter()
                .all(|(_, name)| name.as_deref() != Some(DELEGATING_ZONE_NAME)),
            "CEF should have unregistered DelegatingDefaultZoneForPartitionAlloc: {zones_after:?}"
        );
        assert_eq!(
            zones_after
                .get(default_zone_index_before)
                .map(|(addr, _)| *addr),
            Some(original_default_zone),
            "DefaultMallocZone should remain untouched at index {default_zone_index_before}: {zones_after:?}"
        );

        // Pre-CEF allocations through `malloc_default_zone()`, now that it dispatches to
        // PartitionAlloc.
        // SAFETY: Every pointer is a live pre-CEF `DefaultMallocZone` allocation of
        // `DIRECT_ZONE_BYTES` bytes; each is freed exactly once.
        unsafe {
            let default_zone = malloc_default_zone();
            for p in direct_zone_ptrs {
                assert_eq!(
                    malloc_zone_from_ptr(p) as usize,
                    original_default_zone,
                    "a pre-CEF allocation must still belong to the original DefaultMallocZone"
                );
                assert!(
                    malloc_size(p) >= DIRECT_ZONE_BYTES,
                    "malloc_size must still find a pre-CEF allocation by walking every zone"
                );
                assert!(
                    zone_size(original_default_zone as *mut c_void, p) >= DIRECT_ZONE_BYTES,
                    "the original DefaultMallocZone must still report a pre-CEF allocation's size"
                );
                // Measured with CEF 156: PartitionAlloc reports 0 for a pointer it did not
                // allocate, so a direct default-zone caller cannot size a pre-CEF allocation.
                // This is why bundled SQLite is built with `SQLITE_WITHOUT_ZONEMALLOC` (root
                // `.cargo/config.toml`, `tests/sqlite_across_cef.rs`). If a CEF upgrade changes
                // this answer, review that flag.
                assert_eq!(
                    zone_size(default_zone, p),
                    0,
                    "malloc_default_zone()->size() is expected to report 0 for a pre-CEF allocation once PartitionAlloc owns malloc_zones[0]"
                );
            }

            // PartitionAlloc forwards realloc and free of a pointer it does not own to the
            // zone that owns it.
            let [kept, grown, freed] = direct_zone_ptrs;
            let grown = malloc_zone_realloc(default_zone, grown, 4096);
            assert!(
                !grown.is_null(),
                "post-CEF malloc_zone_realloc of a pre-CEF allocation should succeed"
            );
            assert_eq!(
                *grown.cast::<u8>().add(DIRECT_ZONE_BYTES - 1),
                0xA5,
                "post-CEF realloc should preserve a pre-CEF allocation's contents"
            );
            assert!(
                malloc_size(grown) >= 4096,
                "malloc_size should report the grown size of a pre-CEF allocation"
            );
            malloc_zone_free(default_zone, grown);
            malloc_zone_free(default_zone, freed);
            libc::free(kept);

            let post = malloc_zone_malloc(default_zone, DIRECT_ZONE_BYTES);
            assert!(
                !post.is_null(),
                "post-CEF default-zone allocation should succeed"
            );
            assert!(
                zone_size(default_zone, post) >= DIRECT_ZONE_BYTES,
                "malloc_default_zone()->size() must report the real size of a post-CEF allocation"
            );
            malloc_zone_free(default_zone, post);
        }

        // Free pre-CEF allocations now that PartitionAlloc is at slot 0.
        for addr in pre_cef_after {
            // SAFETY: Each entry is a live pre-CEF allocation from `DefaultMallocZone`.
            unsafe { libc::free(addr as *mut c_void) };
        }

        // Post-CEF allocation/free round-trip.
        // SAFETY: Standard malloc/free round-trip.
        unsafe {
            let p = libc::malloc(1024);
            assert!(!p.is_null(), "post-CEF malloc should succeed");
            ptr::write_bytes(p.cast::<u8>(), 0xCD, 1024);
            libc::free(p);
        }
    }

    // Minimal forwarding zone used by isolated subprocess tests to pre-populate
    // `DelegatingDefaultZoneForPartitionAlloc` at slot 0 or at a non-zero slot.
    static MOCK_FORWARD_ZONE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

    unsafe extern "C" fn mock_size(_zone: *mut c_void, _ptr: *const c_void) -> usize {
        0
    }
    unsafe extern "C" fn mock_malloc(_zone: *mut c_void, size: usize) -> *mut c_void {
        // SAFETY: `MOCK_FORWARD_ZONE` points to the real `DefaultMallocZone`.
        unsafe { malloc_zone_malloc(MOCK_FORWARD_ZONE.load(Ordering::Acquire), size) }
    }
    unsafe extern "C" fn mock_calloc(
        _zone: *mut c_void,
        num_items: usize,
        size: usize,
    ) -> *mut c_void {
        // SAFETY: `MOCK_FORWARD_ZONE` points to the real `DefaultMallocZone`.
        unsafe { malloc_zone_calloc(MOCK_FORWARD_ZONE.load(Ordering::Acquire), num_items, size) }
    }
    unsafe extern "C" fn mock_valloc(_zone: *mut c_void, size: usize) -> *mut c_void {
        // SAFETY: `MOCK_FORWARD_ZONE` points to the real `DefaultMallocZone`.
        unsafe { malloc_zone_valloc(MOCK_FORWARD_ZONE.load(Ordering::Acquire), size) }
    }
    unsafe extern "C" fn mock_free(_zone: *mut c_void, ptr: *mut c_void) {
        // SAFETY: `MOCK_FORWARD_ZONE` points to the real `DefaultMallocZone`.
        unsafe { malloc_zone_free(MOCK_FORWARD_ZONE.load(Ordering::Acquire), ptr) }
    }
    unsafe extern "C" fn mock_realloc(
        _zone: *mut c_void,
        ptr: *mut c_void,
        size: usize,
    ) -> *mut c_void {
        // SAFETY: `MOCK_FORWARD_ZONE` points to the real `DefaultMallocZone`.
        unsafe { malloc_zone_realloc(MOCK_FORWARD_ZONE.load(Ordering::Acquire), ptr, size) }
    }
    unsafe extern "C" fn mock_destroy(_zone: *mut c_void) {}

    fn make_mock_delegating_zone() -> Box<MallocZonePrefix> {
        Box::new(MallocZonePrefix {
            reserved1: ptr::null_mut(),
            reserved2: ptr::null_mut(),
            size: Some(mock_size),
            malloc: Some(mock_malloc),
            calloc: Some(mock_calloc),
            valloc: Some(mock_valloc),
            free: Some(mock_free),
            realloc: Some(mock_realloc),
            destroy: Some(mock_destroy),
            zone_name: c"DelegatingDefaultZoneForPartitionAlloc".as_ptr(),
            batch_malloc: None,
            batch_free: None,
            introspect: ptr::null_mut(),
            version: 0,
            memalign: None,
            free_definite_size: None,
            pressure_relief: None,
            claimed_address: None,
        })
    }

    fn assert_dlopen_refused(reason: &str) {
        // 1. Background `preload_framework()` must be refused.
        let loader = thread::Builder::new()
            .name("conn-web-preload-refused".into())
            .spawn(|| WebRuntime::global().preload_framework());
        let Ok(loader) = loader else {
            panic!("failed to spawn preload refusal test thread");
        };
        let result = loader.join();
        assert!(
            matches!(result, Ok(Err(WebError::Runtime(_)))),
            "preload_framework() must refuse background dlopen ({reason}), got {result:?}"
        );

        // 2. Direct main-thread `start()` must also refuse the first `load_framework()`
        //    without stranding runtime state in `Starting`.
        let state_before = WebRuntime::global().state();
        let start_result = WebRuntime::global().start();
        assert!(
            matches!(start_result, Err(WebError::Runtime(_))),
            "direct main-thread start() must refuse dlopen ({reason}), got {start_result:?}"
        );
        assert_ne!(
            WebRuntime::global().state(),
            WebRuntimeState::Starting,
            "refused start() must not strand state in Starting ({reason})"
        );
        assert_eq!(
            WebRuntime::global().state(),
            state_before,
            "refused start() must preserve prior runtime state ({reason})"
        );

        let zones = snapshot_zones();
        assert!(
            zones
                .iter()
                .all(|(_, name)| name.as_deref() != Some(PARTITION_ALLOC_ZONE_NAME)),
            "PartitionAlloc must not be loaded when dlopen was refused ({reason}): {zones:?}"
        );
    }

    fn run_subtest(case: &str) {
        match case {
            "unregistered_preload_refused" => {
                assert_eq!(
                    conn_web::early_malloc_zone_status(),
                    None,
                    "status should be None before register_early_malloc_zone() is called"
                );
                assert_dlopen_refused("early zone never registered");
            }
            "not_single_threaded" => {
                // SAFETY: Ensure default zone is initialized before inspecting zones.
                let _ = unsafe { malloc_default_zone() };
                let ready = Arc::new(Barrier::new(2));
                let done = Arc::new(Barrier::new(2));
                let r2 = Arc::clone(&ready);
                let d2 = Arc::clone(&done);
                let worker = thread::Builder::new()
                    .name("early-zone-blocker".into())
                    .spawn(move || {
                        r2.wait();
                        d2.wait();
                    });
                let Ok(worker) = worker else {
                    panic!("failed to spawn thread for not_single_threaded subtest");
                };
                ready.wait();
                assert!(
                    current_thread_count() >= 2,
                    "expected >= 2 live threads before registration"
                );

                let status = conn_web::register_early_malloc_zone();
                assert_eq!(
                    status,
                    EarlyZoneStatus::NotSingleThreaded,
                    "register_early_malloc_zone() must refuse when multiple threads are live"
                );
                assert_eq!(
                    conn_web::early_malloc_zone_status(),
                    Some(EarlyZoneStatus::NotSingleThreaded),
                    "atomic status must persist NotSingleThreaded"
                );
                assert!(
                    !status.is_verified_at_slot_zero(),
                    "NotSingleThreaded must not be treated as verified at slot 0"
                );

                let zones = snapshot_zones();
                assert_eq!(
                    zones[0].1.as_deref(),
                    Some(DEFAULT_ZONE_NAME),
                    "DefaultMallocZone at slot 0 must remain untouched when multi-threaded: {zones:?}"
                );
                assert!(
                    zones
                        .iter()
                        .all(|(_, name)| name.as_deref() != Some(DELEGATING_ZONE_NAME)),
                    "delegating zone must not be registered when multi-threaded: {zones:?}"
                );

                done.wait();
                assert!(worker.join().is_ok(), "blocker thread should exit cleanly");

                assert_dlopen_refused("NotSingleThreaded");
            }
            "already_registered_at_slot_zero" => {
                assert_eq!(
                    current_thread_count(),
                    1,
                    "subtest must start single-threaded"
                );
                // SAFETY: Query default zone and install mock delegating zone in slot 0 while single-threaded.
                let _ = unsafe { malloc_default_zone() };
                let zones_before = snapshot_zones();
                let default_zone = zones_before[0].0 as *mut c_void;
                MOCK_FORWARD_ZONE.store(default_zone, Ordering::Release);
                let mock_zone = Box::into_raw(make_mock_delegating_zone()).cast::<c_void>();
                // SAFETY: Single-threaded zone rotation mirrors early registration.
                unsafe {
                    malloc_zone_register(mock_zone);
                    malloc_zone_unregister(default_zone);
                    malloc_zone_register(default_zone);
                }

                let status = conn_web::register_early_malloc_zone();
                // Restore original `DefaultMallocZone` at slot 0 before asserting/exiting.
                // SAFETY: Single-threaded zone restoration.
                unsafe {
                    malloc_zone_unregister(mock_zone);
                }
                assert_eq!(
                    status,
                    EarlyZoneStatus::AlreadyRegisteredAtSlotZero,
                    "existing delegating zone at slot 0 must report AlreadyRegisteredAtSlotZero"
                );
                assert_eq!(
                    conn_web::early_malloc_zone_status(),
                    Some(EarlyZoneStatus::AlreadyRegisteredAtSlotZero),
                    "atomic status must persist AlreadyRegisteredAtSlotZero"
                );
                assert!(
                    status.is_verified_at_slot_zero(),
                    "AlreadyRegisteredAtSlotZero must be verified at slot 0"
                );
            }
            "slot_zero_mismatch" => {
                assert_eq!(
                    current_thread_count(),
                    1,
                    "subtest must start single-threaded"
                );
                // SAFETY: Ensure default zone is initialized at slot 0, then append a mock delegating zone at tail.
                let _ = unsafe { malloc_default_zone() };
                let zones_before = snapshot_zones();
                let default_zone = zones_before[0].0 as *mut c_void;
                MOCK_FORWARD_ZONE.store(default_zone, Ordering::Release);
                let mock_zone = Box::into_raw(make_mock_delegating_zone()).cast::<c_void>();
                // SAFETY: Registers mock zone at tail (`zones[1..]`), leaving DefaultMallocZone at slot 0.
                unsafe {
                    malloc_zone_register(mock_zone);
                }

                let status = conn_web::register_early_malloc_zone();
                // SAFETY: Clean up mock zone before asserting/exiting.
                unsafe {
                    malloc_zone_unregister(mock_zone);
                }
                assert_eq!(
                    status,
                    EarlyZoneStatus::SlotZeroMismatch,
                    "delegating zone at non-zero slot must report SlotZeroMismatch"
                );
                assert_eq!(
                    conn_web::early_malloc_zone_status(),
                    Some(EarlyZoneStatus::SlotZeroMismatch),
                    "atomic status must persist SlotZeroMismatch"
                );
                assert!(
                    !status.is_verified_at_slot_zero(),
                    "SlotZeroMismatch must not be treated as verified at slot 0"
                );
                assert_dlopen_refused("SlotZeroMismatch");
            }
            "preexisting_purgeable_zone_rotated_behind_default" => {
                assert_eq!(
                    current_thread_count(),
                    1,
                    "subtest must start single-threaded"
                );
                // Force creation of `DefaultPurgeableMallocZone` BEFORE early zone registration.
                // SAFETY: Always safe to query the default zone.
                let _ = unsafe { malloc_default_zone() };
                // SAFETY: Always safe to create/query the default purgeable zone.
                let purgeable = unsafe { malloc_default_purgeable_zone() };
                assert!(
                    !purgeable.is_null(),
                    "malloc_default_purgeable_zone() should return a non-null zone"
                );
                let zones_before = snapshot_zones();
                let original_default_zone = zones_before[0].0;
                assert!(
                    zones_before
                        .iter()
                        .any(|(_, name)| name.as_deref() == Some(PURGEABLE_ZONE_NAME)),
                    "DefaultPurgeableMallocZone must exist before registration: {zones_before:?}"
                );

                let status = conn_web::register_early_malloc_zone();
                assert_eq!(
                    status,
                    EarlyZoneStatus::Registered,
                    "registration with pre-existing purgeable zone must report Registered"
                );

                let zones_after = snapshot_zones();
                assert_eq!(
                    zones_after[0].1.as_deref(),
                    Some(DELEGATING_ZONE_NAME),
                    "slot 0 must be {DELEGATING_ZONE_NAME}: {zones_after:?}"
                );
                let default_idx = zones_after.iter().position(|(addr, name)| {
                    *addr == original_default_zone && name.as_deref() == Some(DEFAULT_ZONE_NAME)
                });
                let purgeable_idx = zones_after
                    .iter()
                    .position(|(_, name)| name.as_deref() == Some(PURGEABLE_ZONE_NAME));
                let (Some(default_idx), Some(purgeable_idx)) = (default_idx, purgeable_idx) else {
                    panic!(
                        "expected both DefaultMallocZone and DefaultPurgeableMallocZone in {zones_after:?}"
                    );
                };
                assert!(
                    default_idx > 0 && purgeable_idx > default_idx,
                    "pre-existing purgeable zone must be rotated behind DefaultMallocZone (0 < default={default_idx} < purgeable={purgeable_idx}): {zones_after:?}"
                );
            }
            other => panic!("unknown {SUBTEST_ENV} case: {other}"),
        }
    }

    fn run_isolated_subtests() {
        let Ok(exe) = std::env::current_exe() else {
            panic!("failed to resolve current test executable path");
        };
        for case in [
            "unregistered_preload_refused",
            "not_single_threaded",
            "already_registered_at_slot_zero",
            "slot_zero_mismatch",
            "preexisting_purgeable_zone_rotated_behind_default",
        ] {
            let status = Command::new(&exe).env(SUBTEST_ENV, case).status();
            let Ok(status) = status else {
                panic!("failed to launch isolated subtest `{case}`");
            };
            assert!(
                status.success(),
                "isolated subtest `{case}` failed with status {status}"
            );
        }
    }

    pub(super) fn run() {
        if let Ok(case) = std::env::var(SUBTEST_ENV) {
            run_subtest(&case);
            return;
        }

        assert_eq!(
            current_thread_count(),
            1,
            "binary main() should be single-threaded at entry before registering early malloc zone"
        );
        assert_eq!(
            conn_web::early_malloc_zone_status(),
            None,
            "early_malloc_zone_status() should be None before registration"
        );

        // Ensure default zone is initialized before snapshotting.
        // SAFETY: Always safe to query the default zone.
        let _ = unsafe { malloc_default_zone() };
        let zones_before = snapshot_zones();
        let (original_default_zone, original_name) = &zones_before[0];
        assert_eq!(
            original_name.as_deref(),
            Some(DEFAULT_ZONE_NAME),
            "expected DefaultMallocZone at malloc_zones[0] before registration: {zones_before:?}"
        );
        let original_default_zone = *original_default_zone;

        // Register twice to verify status and idempotency (`dispatch_once`).
        let first = conn_web::register_early_malloc_zone();
        assert_eq!(
            first,
            EarlyZoneStatus::Registered,
            "first single-threaded registration must report Registered"
        );
        assert!(
            first.is_verified_at_slot_zero(),
            "Registered must be verified at slot 0"
        );
        let second = conn_web::register_early_malloc_zone();
        assert_eq!(
            second,
            EarlyZoneStatus::Registered,
            "second registration call must stay idempotent and return Registered"
        );
        assert_eq!(
            conn_web::early_malloc_zone_status(),
            Some(EarlyZoneStatus::Registered),
            "atomic status must reflect Registered"
        );

        let zones_registered = snapshot_zones();
        assert_eq!(
            zones_registered[0].1.as_deref(),
            Some(DELEGATING_ZONE_NAME),
            "malloc_zones[0] should be {DELEGATING_ZONE_NAME} after registration: {zones_registered:?}"
        );
        let default_zone_index =
            zones_registered
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(idx, (addr, name))| {
                    (*addr == original_default_zone && name.as_deref() == Some(DEFAULT_ZONE_NAME))
                        .then_some(idx)
                });
        let Some(default_zone_index) = default_zone_index else {
            panic!(
                "original DefaultMallocZone (0x{original_default_zone:x}) should stay in malloc_zones[1..]: {zones_registered:?}"
            );
        };
        let purgeable_zone_index = zones_registered
            .iter()
            .position(|(_, name)| name.as_deref() == Some(PURGEABLE_ZONE_NAME));
        let Some(purgeable_zone_index) = purgeable_zone_index else {
            panic!(
                "malloc_default_purgeable_zone() should be registered in malloc_zones[1..]: {zones_registered:?}"
            );
        };
        assert!(
            default_zone_index > 0 && purgeable_zone_index > default_zone_index,
            "expected delegating (0) < DefaultMallocZone ({default_zone_index}) < DefaultPurgeableMallocZone ({purgeable_zone_index}): {zones_registered:?}"
        );

        exercise_allocator_callbacks(zones_registered[0].0, original_default_zone);
        verify_fork_safety();
        stress_concurrent_dlopen_cef(original_default_zone, default_zone_index);
        run_isolated_subtests();
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    mac_test::run();

    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(
            conn_web::register_early_malloc_zone(),
            conn_web::EarlyZoneStatus::NotApplicable,
            "non-macOS platforms should return NotApplicable"
        );
        assert_eq!(
            conn_web::early_malloc_zone_status(),
            Some(conn_web::EarlyZoneStatus::NotApplicable),
            "non-macOS platforms should report NotApplicable status"
        );
    }
}
