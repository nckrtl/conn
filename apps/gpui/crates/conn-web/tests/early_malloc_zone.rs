//! End-to-end macOS verification of [`conn_web::register_early_malloc_zone`].
//!
//! Uses `harness = false` so `main()` starts single-threaded (matching `conn-app`),
//! without `libtest`'s worker thread pool racing zone registration or sharing a process
//! with other tests after `dlopen("Chromium Embedded Framework")`.

#[cfg(target_os = "macos")]
mod mac_test {
    use conn_web::WebRuntime;
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    const KERN_SUCCESS: c_int = 0;
    const DELEGATING_ZONE_NAME: &str = "DelegatingDefaultZoneForPartitionAlloc";
    const DEFAULT_ZONE_NAME: &str = "DefaultMallocZone";
    const PARTITION_ALLOC_ZONE_NAME: &str = "PartitionAlloc";

    #[repr(C)]
    struct MallocStatistics {
        blocks_in_use: c_uint,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }

    /// Layout prefix of macOS `malloc_zone_t` (`<malloc/malloc.h>`) up through
    /// `free_definite_size` (version >= 6).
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
    }

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        fn task_threads(
            target_task: c_uint,
            act_list: *mut *mut c_uint,
            act_list_cnt: *mut c_uint,
        ) -> c_int;
        fn vm_deallocate(target_task: c_uint, address: usize, size: usize) -> c_int;
        fn malloc_default_zone() -> *mut c_void;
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

    fn exercise_allocator_callbacks(delegating_zone_addr: usize) {
        let delegating_zone = delegating_zone_addr as *mut c_void;

        // Standard libc malloc / realloc / calloc / valloc / posix_memalign / free.
        // SAFETY: Standard libc allocation and deallocation with non-null checks.
        unsafe {
            let p = libc::malloc(128);
            assert!(!p.is_null(), "malloc(128) should return non-null");
            ptr::write_bytes(p.cast::<u8>(), 0xAB, 128);
            assert!(malloc_size(p) >= 128, "malloc_size should be >= 128");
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

        // Direct zone callbacks through the delegating zone (including memalign, batch,
        // free_definite_size, pressure_relief, good_size, check, statistics).
        // SAFETY: `delegating_zone` is registered at `malloc_zones[0]` for the lifetime of the test.
        unsafe {
            let m = malloc_zone_malloc(delegating_zone, 96);
            assert!(!m.is_null(), "malloc_zone_malloc should return non-null");
            let actual_size = malloc_size(m);
            assert!(actual_size >= 96, "allocated block size should be >= 96");

            let prefix = &*delegating_zone.cast::<MallocZonePrefix>();
            assert!(
                prefix.version >= 6,
                "delegating zone version ({}) should support free_definite_size",
                prefix.version
            );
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

            let dp = malloc_zone_malloc(malloc_default_zone(), 64);
            assert!(
                !dp.is_null(),
                "malloc_zone_malloc(malloc_default_zone()) should succeed"
            );
            malloc_zone_free(malloc_default_zone(), dp);

            assert!(
                malloc_good_size(100) >= 100,
                "malloc_good_size(100) should be >= 100"
            );
            let _ = malloc_zone_pressure_relief(delegating_zone, 0);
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
        let runtime = WebRuntime::global();
        if !runtime.is_installed() {
            eprintln!(
                "early_malloc_zone: CEF is not installed locally; skipping live dlopen stress phase"
            );
            return;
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

        // Calling register_early_malloc_zone() again after CEF loaded must remain a no-op.
        conn_web::register_early_malloc_zone();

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

    pub(super) fn run() {
        assert_eq!(
            current_thread_count(),
            1,
            "binary main() should be single-threaded at entry before registering early malloc zone"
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

        // Register twice to verify idempotency (`dispatch_once`).
        conn_web::register_early_malloc_zone();
        conn_web::register_early_malloc_zone();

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

        exercise_allocator_callbacks(zones_registered[0].0);
        verify_fork_safety();
        stress_concurrent_dlopen_cef(original_default_zone, default_zone_index);
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    mac_test::run();

    #[cfg(not(target_os = "macos"))]
    {
        conn_web::register_early_malloc_zone();
        conn_web::register_early_malloc_zone();
    }
}
