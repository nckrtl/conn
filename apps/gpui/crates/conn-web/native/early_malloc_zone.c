// Early macOS malloc zone registration matching Chromium's
// `partition_alloc/shim/early_zone_registration_apple.cc`.
//
// `conn-app` lazily `dlopen`s `Chromium Embedded Framework` on a background
// thread (`conn-web-warmup`) after Tokio and GPUI worker threads are already
// allocating and freeing memory. Inside `dlopen`, CEF's Mach-O initializer
// (`allocator_shim_apple.cc`) checks `malloc_zones[0]->zone_name`:
//
//   - If it equals `"DelegatingDefaultZoneForPartitionAlloc"`, CEF registers
//     its `PartitionAlloc` zone and unregisters ONLY the delegating zone, so
//     `DefaultMallocZone` stays registered in `malloc_zones[1..]` at all times.
//   - Otherwise, CEF unregisters `DefaultMallocZone` and re-registers it to
//     move `PartitionAlloc` into slot 0. Any concurrent `free()` of a pre-CEF
//     allocation during that window misses `DefaultMallocZone` in
//     `TryFreeDefaultFallbackToFindZoneAndFree` and traps with `SIGTRAP`.
//
// Calling `conn_cef_register_early_malloc_zone()` at single-threaded startup
// moves `DefaultMallocZone` off slot 0 before any worker threads exist and
// installs this delegating zone in slot 0. Allocation, free and ownership
// queries forward to the saved original `DefaultMallocZone` pointer.
// Enumeration, statistics, pressure relief and fork locks are no-ops, because
// libmalloc already reaches the real zone through `malloc_zones[1..]`.

#include <AvailabilityVersions.h>
#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <malloc/malloc.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

// Registration status codes mirrored by `src/mac/early_zone.rs`.
enum {
  CONN_EARLY_ZONE_UNREGISTERED = 0,
  CONN_EARLY_ZONE_REGISTERED = 1,
  CONN_EARLY_ZONE_ALREADY_REGISTERED_AT_SLOT_ZERO = 2,
  CONN_EARLY_ZONE_NOT_SINGLE_THREADED = 3,
  CONN_EARLY_ZONE_SLOT_ZERO_MISMATCH = 4,
  CONN_EARLY_ZONE_FAILED = 5,
};

static const char kDelegatingZoneName[] = "DelegatingDefaultZoneForPartitionAlloc";
static const char kPartitionAllocZoneName[] = "PartitionAlloc";

// Verified outcome of `conn_cef_register_early_malloc_zone()`.
static _Atomic int32_t g_registration_status = CONN_EARLY_ZONE_UNREGISTERED;

// Original `malloc_zones[0]` (the real `DefaultMallocZone`, NOT the virtual
// wrapper returned by `malloc_default_zone()`, which dispatches back to
// `malloc_zones[0]` and would infinitely recurse).
static malloc_zone_t *g_default_zone = NULL;

// Ownership queries (`size`, `claimed_address`) forward to the real zone.
//
// Chromium's own delegating zone answers 0 here. That is not safe for this
// process: `malloc_default_zone()` returns a virtual zone whose callbacks
// dispatch straight to `malloc_zones[0]` and never walk `malloc_zones[1..]`.
// A caller that asks the default zone directly, such as
// `malloc_default_zone()->size(malloc_default_zone(), ptr)`, then reads 0 for
// a live allocation. Bundled SQLite built with zone malloc does exactly that
// in `sqlite3MemSize`; a 0 there made `rehash()` index a hash table with
// `h % 0` and crashed every `sqlite3_open` inside `sqlite3Fts5Init`.
//
// Forwarding is safe across the CEF `dlopen`. `g_delegating_zone` is static
// and `delegating_destroy` is a no-op, so a thread that picked this zone just
// before CEF unregistered it still reaches valid callbacks. `g_default_zone`
// stays registered the whole time, so every pointer keeps exactly one real
// owner, and `free()` takes the first zone that claims a pointer, so nothing
// is freed twice.
//
// After the `dlopen`, slot 0 is `PartitionAlloc`, whose `size()` returns 0
// for pointers it does not own. This zone cannot fix that. The root
// `.cargo/config.toml` builds bundled SQLite with `SQLITE_WITHOUT_ZONEMALLOC`
// so that SQLite never asks slot 0 for a size.
static size_t delegating_size(malloc_zone_t *zone, const void *ptr) {
  (void)zone;
  return g_default_zone->size(g_default_zone, ptr);
}

static void *delegating_malloc(malloc_zone_t *zone, size_t size) {
  (void)zone;
  return g_default_zone->malloc(g_default_zone, size);
}

static void *delegating_calloc(malloc_zone_t *zone, size_t num_items, size_t size) {
  (void)zone;
  return g_default_zone->calloc(g_default_zone, num_items, size);
}

static void *delegating_valloc(malloc_zone_t *zone, size_t size) {
  (void)zone;
  return g_default_zone->valloc(g_default_zone, size);
}

static void delegating_free(malloc_zone_t *zone, void *ptr) {
  (void)zone;
  g_default_zone->free(g_default_zone, ptr);
}

static void *delegating_realloc(malloc_zone_t *zone, void *ptr, size_t size) {
  (void)zone;
  return g_default_zone->realloc(g_default_zone, ptr, size);
}

static void delegating_destroy(malloc_zone_t *zone) {
  (void)zone;
  // Never destroy `g_default_zone`: it remains registered in `malloc_zones[]`.
}

static unsigned delegating_batch_malloc(malloc_zone_t *zone,
                                        size_t size,
                                        void **results,
                                        unsigned num_requested) {
  (void)zone;
  return g_default_zone->batch_malloc(g_default_zone, size, results, num_requested);
}

static void delegating_batch_free(malloc_zone_t *zone,
                                  void **to_be_freed,
                                  unsigned num_to_be_freed) {
  (void)zone;
  g_default_zone->batch_free(g_default_zone, to_be_freed, num_to_be_freed);
}

static void *delegating_memalign(malloc_zone_t *zone, size_t alignment, size_t size) {
  (void)zone;
  return g_default_zone->memalign(g_default_zone, alignment, size);
}

static void delegating_free_definite_size(malloc_zone_t *zone, void *ptr, size_t size) {
  (void)zone;
  g_default_zone->free_definite_size(g_default_zone, ptr, size);
}

static size_t delegating_pressure_relief(malloc_zone_t *zone, size_t goal) {
  (void)zone;
  (void)goal;
  // Return 0 so libmalloc does not run pressure relief twice on `g_default_zone`
  // (which remains registered in `malloc_zones[1..]`).
  return 0;
}

static boolean_t delegating_claimed_address(malloc_zone_t *zone, void *ptr) {
  (void)zone;
  // Forward for the same reason as `delegating_size`. A pure query, so it
  // cannot double-count or double-lock. libmalloc treats a zone without this
  // callback as claiming every address, so do the same.
  if (g_default_zone->version < 10 || g_default_zone->claimed_address == NULL) {
    return true;
  }
  return g_default_zone->claimed_address(g_default_zone, ptr);
}

static void delegating_try_free_default(malloc_zone_t *zone, void *ptr) {
  (void)zone;
  g_default_zone->try_free_default(g_default_zone, ptr);
}

#if defined(__MAC_15_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_15_0
static void *delegating_malloc_with_options(malloc_zone_t *zone,
                                            size_t align,
                                            size_t size,
                                            uint64_t options) {
  (void)zone;
  return g_default_zone->malloc_with_options(g_default_zone, align, size, options);
}
#endif

#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
static void *delegating_malloc_type_malloc(malloc_zone_t *zone,
                                           size_t size,
                                           malloc_type_id_t type_id) {
  (void)zone;
  return g_default_zone->malloc_type_malloc(g_default_zone, size, type_id);
}

static void *delegating_malloc_type_calloc(malloc_zone_t *zone,
                                           size_t count,
                                           size_t size,
                                           malloc_type_id_t type_id) {
  (void)zone;
  return g_default_zone->malloc_type_calloc(g_default_zone, count, size, type_id);
}

static void *delegating_malloc_type_realloc(malloc_zone_t *zone,
                                            void *ptr,
                                            size_t size,
                                            malloc_type_id_t type_id) {
  (void)zone;
  return g_default_zone->malloc_type_realloc(g_default_zone, ptr, size, type_id);
}

static void *delegating_malloc_type_memalign(malloc_zone_t *zone,
                                             size_t alignment,
                                             size_t size,
                                             malloc_type_id_t type_id) {
  (void)zone;
  return g_default_zone->malloc_type_memalign(g_default_zone, alignment, size, type_id);
}

static void *delegating_malloc_type_malloc_with_options(malloc_zone_t *zone,
                                                        size_t align,
                                                        size_t size,
                                                        uint64_t options,
                                                        malloc_type_id_t type_id) {
  (void)zone;
  return g_default_zone->malloc_type_malloc_with_options(g_default_zone, align, size, options,
                                                         type_id);
}
#endif

// Introspection callbacks.
//
// `g_default_zone` remains registered in `malloc_zones[]` alongside this
// delegating zone, so enumeration, statistics, consistency checks, and fork
// lock callbacks MUST be no-ops here to avoid double-counting or self-deadlock
// during `_malloc_fork_prepare()`. Only `good_size` forwards because
// `malloc_good_size()` queries `malloc_zones[0]` directly.

static kern_return_t delegating_enumerator(task_t task,
                                           void *context,
                                           unsigned type_mask,
                                           vm_address_t zone_address,
                                           memory_reader_t reader,
                                           vm_range_recorder_t recorder) {
  (void)task;
  (void)context;
  (void)type_mask;
  (void)zone_address;
  (void)reader;
  (void)recorder;
  return KERN_SUCCESS;
}

static size_t delegating_good_size(malloc_zone_t *zone, size_t size) {
  (void)zone;
  if (g_default_zone->introspect != NULL && g_default_zone->introspect->good_size != NULL) {
    return g_default_zone->introspect->good_size(g_default_zone, size);
  }
  return size;
}

static boolean_t delegating_check(malloc_zone_t *zone) {
  (void)zone;
  return 1;
}

static void delegating_print(malloc_zone_t *zone, boolean_t verbose) {
  (void)zone;
  (void)verbose;
}

static void delegating_log(malloc_zone_t *zone, void *address) {
  (void)zone;
  (void)address;
}

static void delegating_force_lock(malloc_zone_t *zone) {
  (void)zone;
}

static void delegating_force_unlock(malloc_zone_t *zone) {
  (void)zone;
}

static void delegating_statistics(malloc_zone_t *zone, malloc_statistics_t *stats) {
  (void)zone;
  if (stats != NULL) {
    memset(stats, 0, sizeof(*stats));
  }
}

static boolean_t delegating_zone_locked(malloc_zone_t *zone) {
  (void)zone;
  return 0;
}

static void delegating_reinit_lock(malloc_zone_t *zone) {
  (void)zone;
}

static malloc_introspection_t g_delegating_introspect;
static malloc_zone_t g_delegating_zone;

static bool query_thread_count(mach_msg_type_number_t *out_count) {
  thread_act_array_t threads = NULL;
  mach_msg_type_number_t thread_count = 0;
  kern_return_t kr = task_threads(mach_task_self(), &threads, &thread_count);
  if (kr != KERN_SUCCESS) {
    return false;
  }
  if (threads != NULL) {
    for (mach_msg_type_number_t i = 0; i < thread_count; ++i) {
      mach_port_deallocate(mach_task_self(), threads[i]);
    }
    vm_deallocate(mach_task_self(), (vm_address_t)threads,
                  (vm_size_t)thread_count * sizeof(thread_act_t));
  }
  *out_count = thread_count;
  return true;
}

static bool is_delegating_zone_at_slot_zero(void) {
  vm_address_t *zones = NULL;
  unsigned zone_count = 0;
  kern_return_t kr = malloc_get_all_zones(mach_task_self(), NULL, &zones, &zone_count);
  if (kr != KERN_SUCCESS || zones == NULL || zone_count == 0) {
    return false;
  }
  malloc_zone_t *slot0 = (malloc_zone_t *)zones[0];
  return slot0 != NULL && slot0->zone_name != NULL &&
         strcmp(slot0->zone_name, kDelegatingZoneName) == 0;
}

static void register_early_malloc_zone_once(void *context) {
  (void)context;

  // Ensure libmalloc has initialized the default zone before enumerating.
  (void)malloc_default_zone();

  vm_address_t *zones = NULL;
  unsigned zone_count = 0;
  kern_return_t kr = malloc_get_all_zones(mach_task_self(), NULL, &zones, &zone_count);
  if (kr != KERN_SUCCESS || zones == NULL || zone_count == 0) {
    atomic_store_explicit(&g_registration_status, CONN_EARLY_ZONE_FAILED, memory_order_release);
    return;
  }

  // If the delegating zone is already at slot 0, no mutation is needed.
  malloc_zone_t *slot0 = (malloc_zone_t *)zones[0];
  if (slot0 != NULL && slot0->zone_name != NULL &&
      strcmp(slot0->zone_name, kDelegatingZoneName) == 0) {
    atomic_store_explicit(&g_registration_status,
                          CONN_EARLY_ZONE_ALREADY_REGISTERED_AT_SLOT_ZERO,
                          memory_order_release);
    return;
  }

  // Refuse to register if PartitionAlloc is already installed or a delegating
  // zone sits at a non-zero slot (CEF only takes the safe path when slot 0
  // itself is named `DelegatingDefaultZoneForPartitionAlloc`).
  for (unsigned i = 0; i < zone_count; ++i) {
    malloc_zone_t *existing = (malloc_zone_t *)zones[i];
    if (existing == NULL || existing->zone_name == NULL) {
      continue;
    }
    if (strcmp(existing->zone_name, kPartitionAllocZoneName) == 0 ||
        strcmp(existing->zone_name, kDelegatingZoneName) == 0) {
      atomic_store_explicit(&g_registration_status,
                            CONN_EARLY_ZONE_SLOT_ZERO_MISMATCH,
                            memory_order_release);
      return;
    }
  }

  // Verify single-threaded entry BEFORE mutating `malloc_zones[]`.
  // Unregistering `default_zone` while another thread is freeing memory would
  // reproduce the exact SIGTRAP race this handshake exists to prevent.
  mach_msg_type_number_t thread_count = 0;
  if (!query_thread_count(&thread_count)) {
    atomic_store_explicit(&g_registration_status, CONN_EARLY_ZONE_FAILED, memory_order_release);
    return;
  }
  if (thread_count != 1) {
    atomic_store_explicit(&g_registration_status,
                          CONN_EARLY_ZONE_NOT_SINGLE_THREADED,
                          memory_order_release);
    return;
  }

  malloc_zone_t *default_zone = slot0;
  if (default_zone == NULL || default_zone->size == NULL || default_zone->malloc == NULL ||
      default_zone->calloc == NULL || default_zone->valloc == NULL ||
      default_zone->free == NULL || default_zone->realloc == NULL) {
    atomic_store_explicit(&g_registration_status, CONN_EARLY_ZONE_FAILED, memory_order_release);
    return;
  }

  g_default_zone = default_zone;

  unsigned max_supported_version = 13;
#if defined(__MAC_14_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_14_0
  max_supported_version = 14;
#endif
#if defined(__MAC_15_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_15_0
  max_supported_version = 15;
#endif
#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
  max_supported_version = 16;
#endif

  unsigned version = default_zone->version;
  if (version > max_supported_version) {
    version = max_supported_version;
  }

#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
  // Version 16 makes `malloc_type_{malloc,calloc,realloc,memalign}` mandatory.
  if (version >= 16 &&
      (default_zone->malloc_type_malloc == NULL || default_zone->malloc_type_calloc == NULL ||
       default_zone->malloc_type_realloc == NULL || default_zone->malloc_type_memalign == NULL)) {
    version = 15;
  }
#endif

  memset(&g_delegating_introspect, 0, sizeof(g_delegating_introspect));
  g_delegating_introspect.enumerator = delegating_enumerator;
  g_delegating_introspect.good_size = delegating_good_size;
  g_delegating_introspect.check = delegating_check;
  g_delegating_introspect.print = delegating_print;
  g_delegating_introspect.log = delegating_log;
  g_delegating_introspect.force_lock = delegating_force_lock;
  g_delegating_introspect.force_unlock = delegating_force_unlock;
  g_delegating_introspect.statistics = delegating_statistics;
  g_delegating_introspect.zone_locked = delegating_zone_locked;
  if (version >= 9) {
    g_delegating_introspect.reinit_lock = delegating_reinit_lock;
  }
#if defined(__MAC_14_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_14_0
  if (version >= 14) {
    g_delegating_introspect.zone_type = 0;
  }
#endif

  memset(&g_delegating_zone, 0, sizeof(g_delegating_zone));
  g_delegating_zone.size = delegating_size;
  g_delegating_zone.malloc = delegating_malloc;
  g_delegating_zone.calloc = delegating_calloc;
  g_delegating_zone.valloc = delegating_valloc;
  g_delegating_zone.free = delegating_free;
  g_delegating_zone.realloc = delegating_realloc;
  g_delegating_zone.destroy = delegating_destroy;
  g_delegating_zone.zone_name = kDelegatingZoneName;
  if (default_zone->batch_malloc != NULL) {
    g_delegating_zone.batch_malloc = delegating_batch_malloc;
  }
  if (default_zone->batch_free != NULL) {
    g_delegating_zone.batch_free = delegating_batch_free;
  }
  g_delegating_zone.introspect = &g_delegating_introspect;
  g_delegating_zone.version = version;

  if (version >= 5 && default_zone->memalign != NULL) {
    g_delegating_zone.memalign = delegating_memalign;
  }
  if (version >= 6 && default_zone->free_definite_size != NULL) {
    g_delegating_zone.free_definite_size = delegating_free_definite_size;
  }
  if (version >= 8) {
    g_delegating_zone.pressure_relief = delegating_pressure_relief;
  }
  if (version >= 10) {
    g_delegating_zone.claimed_address = delegating_claimed_address;
  }
  if (version >= 13 && default_zone->try_free_default != NULL) {
    g_delegating_zone.try_free_default = delegating_try_free_default;
  }
#if defined(__MAC_15_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_15_0
  if (version >= 15 && default_zone->malloc_with_options != NULL) {
    g_delegating_zone.malloc_with_options = delegating_malloc_with_options;
  }
#endif
#if defined(__MAC_26_0) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_26_0
  if (version >= 16) {
    g_delegating_zone.malloc_type_malloc = delegating_malloc_type_malloc;
    g_delegating_zone.malloc_type_calloc = delegating_malloc_type_calloc;
    g_delegating_zone.malloc_type_realloc = delegating_malloc_type_realloc;
    g_delegating_zone.malloc_type_memalign = delegating_malloc_type_memalign;
    if (default_zone->malloc_type_malloc_with_options != NULL) {
      g_delegating_zone.malloc_type_malloc_with_options = delegating_malloc_type_malloc_with_options;
    }
  }
#endif

  // Promote `&g_delegating_zone` into `malloc_zones[0]` while single-threaded,
  // keeping `default_zone` registered in `malloc_zones[1..]`.
  // `malloc_zone_unregister(default_zone)` moves the tail entry (just
  // registered `&g_delegating_zone`) into slot 0.
  malloc_zone_register(&g_delegating_zone);
  malloc_zone_unregister(default_zone);
  malloc_zone_register(default_zone);

  // Match Chromium 156 `early_zone_registration_apple.cc`: ensure the default
  // purgeable zone exists and is ordered strictly AFTER `default_zone`
  // (`delegating (0) < default_zone < purgeable_zone`). If a purgeable zone was
  // already created before registration, unregistering and re-registering it
  // rotates it behind `default_zone` without disturbing slot 0.
  malloc_zone_t *purgeable_zone = malloc_default_purgeable_zone();
  if (purgeable_zone != NULL && purgeable_zone != default_zone &&
      purgeable_zone != &g_delegating_zone) {
    malloc_zone_unregister(purgeable_zone);
    malloc_zone_register(purgeable_zone);
  }

  // Verify `malloc_zones[0]->zone_name` is specifically the delegating zone
  // (not merely present elsewhere in `malloc_zones[]`).
  if (!is_delegating_zone_at_slot_zero()) {
    atomic_store_explicit(&g_registration_status,
                          CONN_EARLY_ZONE_SLOT_ZERO_MISMATCH,
                          memory_order_release);
    return;
  }

  atomic_store_explicit(&g_registration_status, CONN_EARLY_ZONE_REGISTERED, memory_order_release);
}

int32_t conn_cef_register_early_malloc_zone(void);
int32_t conn_cef_early_malloc_zone_status(void);

int32_t conn_cef_register_early_malloc_zone(void) {
  static dispatch_once_t once;
  dispatch_once_f(&once, NULL, register_early_malloc_zone_once);
  return atomic_load_explicit(&g_registration_status, memory_order_acquire);
}

int32_t conn_cef_early_malloc_zone_status(void) {
  return atomic_load_explicit(&g_registration_status, memory_order_acquire);
}
