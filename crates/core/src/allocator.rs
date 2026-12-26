//! Process allocator for every smelt binary, behind the counting shim: jemalloc,
//! and mimalloc on Windows. Install with [`install_allocator!`](crate::install_allocator)
//! and call [`configure`] first thing in `main`.

#[cfg(unix)]
use tikv_jemallocator::Jemalloc as Heap;

#[cfg(windows)]
use mimalloc::MiMalloc as Heap;

pub type Allocator<const PROCESS: bool = true> = smelt_perf::alloc::Counting<Heap, PROCESS>;
pub const ALLOCATOR: Allocator = Allocator::new(Heap);
/// `smelt --bench` reports per-thread scopes, not process-wide snapshots.
pub const CLI_ALLOCATOR: Allocator<false> = Allocator::thread_only(Heap);

/// Installs [`ALLOCATOR`] or [`CLI_ALLOCATOR`] in a binary:
/// `smelt_core::install_allocator!(ALLOCATOR<true>);`.
///
/// jemalloc reads its options from a symbol, for which it has an empty fallback.
/// Only one in the binary itself, not in a library, is sure to replace that with
/// every linker.
#[macro_export]
macro_rules! install_allocator {
    ($allocator:ident<$process:literal>) => {
        #[global_allocator]
        static ALLOCATOR: $crate::allocator::Allocator<$process> = $crate::allocator::$allocator;

        #[cfg(unix)]
        #[cfg_attr(target_env = "musl", export_name = "malloc_conf")]
        #[cfg_attr(not(target_env = "musl"), export_name = "_rjem_malloc_conf")]
        static JEMALLOC_OPTIONS: &::std::ffi::c_char = $crate::allocator::JEMALLOC_OPTIONS;
    };
}

/// Tunes jemalloc for a long-lived interactive process. Memory that threads and
/// arenas hold back stays resident, so few arenas serve all threads, threads
/// cache nothing, and freed pages soon go back to the OS. A short delay lets a
/// burst of work reuse them, which costs less CPU than returning each one at once.
#[cfg(unix)]
pub const JEMALLOC_OPTIONS: &std::ffi::c_char = {
    let options = c"narenas:2,tcache:false,dirty_decay_ms:100";
    // SAFETY: the pointer to a literal is valid for the whole program.
    unsafe { &*options.as_ptr() }
};

/// Tunes the allocator for a long-lived interactive process.
pub fn configure() {
    // Transparent huge pages back a sparse heap with 2 MiB pages, which inflates
    // resident memory by tens of MiB for little speedup.
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_THP_DISABLE only sets a flag on the calling process.
    unsafe {
        libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }
    #[cfg(windows)]
    return_freed_pages();
}

/// `mi_option_purge_delay` in mimalloc v3's `mimalloc.h`; the bindings do not
/// export it.
#[cfg(windows)]
const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

/// Makes mimalloc return freed pages to the OS at once. Any delay keeps each
/// turn's transient peaks resident and grows memory with the session.
#[cfg(windows)]
fn return_freed_pages() {
    // SAFETY: mimalloc options are atomics that may change at any time.
    unsafe { libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 0) };
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn purge_delay_index_matches_linked_mimalloc() {
        // SAFETY: reading an option has no preconditions.
        let default = unsafe { libmimalloc_sys::mi_option_get(MI_OPTION_PURGE_DELAY) };
        assert_eq!(default, 1000, "mimalloc moved mi_option_purge_delay");
    }
}
