//! mimalloc v2 startup tuning and explicit page collection helpers.
//!
//! `pockettsql-server` links `mimalloc` v2 with `no_thp` (and `override` on Unix)
//! so both Rust heap allocations and bundled C libraries (SQLite, ring, etc.) share
//! one low-fragmentation allocator without transparent huge-page amplification.

use std::ffi::{c_int, c_long};

// Ensure `mimalloc` (and its static `libmimalloc-sys` archive) is always linked
// when `pockettsql-server` is compiled as a library or test target.
use mimalloc as _;

/// `mi_option_purge_delay` from mimalloc v2 `include/mimalloc.h` (`enum mi_option_e`):
/// 14 = `mi_option_eager_commit_delay`, 15 = `mi_option_purge_delay`,
/// 16 = `mi_option_use_numa_nodes`.
const MI_OPTION_PURGE_DELAY: c_int = 15;

unsafe extern "C" {
    fn mi_option_set(option: c_int, value: c_long);
    #[cfg(test)]
    fn mi_option_get(option: c_int) -> c_long;
    fn mi_collect(force: bool);
    fn mi_version() -> c_int;
}

fn is_mimalloc_v2(ver: c_int) -> bool {
    // mimalloc 2.x encoded `MI_MALLOC_VERSION` as `major*100 + minor` (e.g. 217)
    // in older releases and `major*10000 + minor*100 + patch` (e.g. 20302) in newer ones.
    (200..300).contains(&ver) || (20_000..30_000).contains(&ver)
}

/// Configure mimalloc v2 runtime defaults before worker threads are spawned.
///
/// Sets `mi_option_purge_delay = 0` unless the user explicitly set
/// `MIMALLOC_PURGE_DELAY` in the process environment. Immediate purging returns
/// startup and burst pages to the OS as soon as segments empty, avoiding multi-MiB
/// idle retention while improving measured OLTP throughput on mimalloc v2.
pub fn configure_startup() {
    if std::env::var_os("MIMALLOC_PURGE_DELAY").is_some() {
        return;
    }
    // SAFETY: `mi_version` and `mi_option_set` are C APIs exported by the statically
    // linked mimalloc v2 library. `configure_startup` is called once during single-threaded
    // process startup before spawning I/O shard threads.
    unsafe {
        let ver = mi_version();
        if is_mimalloc_v2(ver) {
            mi_option_set(MI_OPTION_PURGE_DELAY, 0);
        }
    }
}

/// Trigger mimalloc garbage collection and OS page purging on the calling thread.
///
/// Pass `force = true` once right after server bootstrap to reclaim startup spikes;
/// pass `force = false` when an I/O shard thread transitions to idle after traffic.
#[inline]
pub fn collect(force: bool) {
    // SAFETY: `mi_collect` is thread-safe and operates on the calling thread's
    // mimalloc heap (plus forced cross-thread segment reclamation when `force = true`).
    unsafe {
        mi_collect(force);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mimalloc_v2_is_linked_and_purge_delay_is_configurable() {
        // SAFETY: `mi_version`, `mi_option_get`, and `mi_option_set` are provided by
        // statically linked mimalloc v2.
        unsafe {
            let ver = mi_version();
            assert!(
                is_mimalloc_v2(ver),
                "expected mimalloc v2 (200..300 or 20000..30000), got {ver}"
            );
            let prev = mi_option_get(MI_OPTION_PURGE_DELAY);
            mi_option_set(MI_OPTION_PURGE_DELAY, 25);
            assert_eq!(mi_option_get(MI_OPTION_PURGE_DELAY), 25);
            if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none() {
                configure_startup();
                assert_eq!(mi_option_get(MI_OPTION_PURGE_DELAY), 0);
            }
            mi_option_set(MI_OPTION_PURGE_DELAY, prev);
        }
        collect(false);
        collect(true);
    }
}
