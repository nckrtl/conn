//! Early macOS malloc-zone handshake for lazy CEF `dlopen`.
//!
//! See `native/early_malloc_zone.c` for the full explanation.

unsafe extern "C" {
    fn conn_cef_register_early_malloc_zone();
}

/// Registers Chromium's `DelegatingDefaultZoneForPartitionAlloc` wrapper in
/// `malloc_zones[0]` so a later multi-threaded `dlopen` of CEF never unregisters
/// `DefaultMallocZone`.
///
/// Idempotent (guarded by `dispatch_once` and a zone-name check).
pub(crate) fn register_early_malloc_zone() {
    // SAFETY: `conn_cef_register_early_malloc_zone` is a self-contained C
    // function guarded by `dispatch_once_f` that installs a static delegating
    // `malloc_zone_t` at startup.
    unsafe { conn_cef_register_early_malloc_zone() };
}
