//! Early macOS malloc-zone handshake for lazy CEF `dlopen`.
//!
//! See `native/early_malloc_zone.c` for the full explanation.

use std::sync::atomic::{AtomicU8, Ordering};

use crate::EarlyZoneStatus;

const CODE_UNREGISTERED: u8 = 0;
const CODE_REGISTERED: u8 = 1;
const CODE_ALREADY_REGISTERED_AT_SLOT_ZERO: u8 = 2;
const CODE_NOT_SINGLE_THREADED: u8 = 3;
const CODE_SLOT_ZERO_MISMATCH: u8 = 4;
const CODE_FAILED: u8 = 5;

static VERIFIED_STATUS: AtomicU8 = AtomicU8::new(CODE_UNREGISTERED);

unsafe extern "C" {
    fn conn_cef_register_early_malloc_zone() -> i32;
    fn conn_cef_early_malloc_zone_status() -> i32;
}

fn decode_code(code: i32) -> Option<EarlyZoneStatus> {
    match u8::try_from(code).unwrap_or(CODE_FAILED) {
        CODE_UNREGISTERED => None,
        CODE_REGISTERED => Some(EarlyZoneStatus::Registered),
        CODE_ALREADY_REGISTERED_AT_SLOT_ZERO => Some(EarlyZoneStatus::AlreadyRegisteredAtSlotZero),
        CODE_NOT_SINGLE_THREADED => Some(EarlyZoneStatus::NotSingleThreaded),
        CODE_SLOT_ZERO_MISMATCH => Some(EarlyZoneStatus::SlotZeroMismatch),
        _ => Some(EarlyZoneStatus::Failed),
    }
}

const fn encode_status(status: EarlyZoneStatus) -> u8 {
    match status {
        EarlyZoneStatus::Registered => CODE_REGISTERED,
        EarlyZoneStatus::AlreadyRegisteredAtSlotZero => CODE_ALREADY_REGISTERED_AT_SLOT_ZERO,
        EarlyZoneStatus::NotSingleThreaded => CODE_NOT_SINGLE_THREADED,
        EarlyZoneStatus::SlotZeroMismatch => CODE_SLOT_ZERO_MISMATCH,
        EarlyZoneStatus::Failed | EarlyZoneStatus::NotApplicable => CODE_FAILED,
    }
}

/// Registers Chromium's `DelegatingDefaultZoneForPartitionAlloc` wrapper in
/// `malloc_zones[0]` so a later multi-threaded `dlopen` of CEF never unregisters
/// `DefaultMallocZone`, and stores the verified outcome atomically.
///
/// Idempotent (guarded by `dispatch_once` in C).
pub(crate) fn register_early_malloc_zone() -> EarlyZoneStatus {
    // SAFETY: `conn_cef_register_early_malloc_zone` is a self-contained C
    // function guarded by `dispatch_once_f` that verifies single-threaded entry
    // before installing a static delegating `malloc_zone_t` at `malloc_zones[0]`
    // and returns one of the `CONN_EARLY_ZONE_*` status codes.
    let code = unsafe { conn_cef_register_early_malloc_zone() };
    let status = decode_code(code).unwrap_or(EarlyZoneStatus::Failed);
    VERIFIED_STATUS.store(encode_status(status), Ordering::Release);
    status
}

/// Returns the atomically recorded outcome of [`register_early_malloc_zone`], or
/// `None` if it has not been called yet in this process.
pub(crate) fn status() -> Option<EarlyZoneStatus> {
    let cached = VERIFIED_STATUS.load(Ordering::Acquire);
    if cached != CODE_UNREGISTERED {
        return decode_code(i32::from(cached));
    }
    // SAFETY: `conn_cef_early_malloc_zone_status` performs an atomic load of the
    // C status global with no preconditions.
    let c_status = decode_code(unsafe { conn_cef_early_malloc_zone_status() });
    if let Some(status) = c_status {
        VERIFIED_STATUS.store(encode_status(status), Ordering::Release);
    }
    c_status
}

/// Returns `true` only when `DelegatingDefaultZoneForPartitionAlloc` has been
/// explicitly verified at `malloc_zones[0]`.
pub(crate) fn is_verified_at_slot_zero() -> bool {
    status().is_some_and(EarlyZoneStatus::is_verified_at_slot_zero)
}
