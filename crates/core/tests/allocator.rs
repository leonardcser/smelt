//! A binary that links smelt-core gets its jemalloc options. jemalloc ignores a
//! misnamed or unlinked options symbol, and only memory use would show it.
#![cfg(unix)]

use smelt_core::allocator::{Allocator, ALLOCATOR};
use tikv_jemalloc_ctl::{opt, raw};

#[global_allocator]
static GLOBAL: Allocator = ALLOCATOR;

#[test]
fn jemalloc_runs_with_smelts_options() {
    assert_eq!(opt::narenas::read().unwrap(), 2);
    assert!(!opt::tcache::read().unwrap());
    // SAFETY: the option is a `ssize_t`.
    let delay: isize = unsafe { raw::read(b"opt.dirty_decay_ms\0") }.unwrap();
    assert_eq!(delay, 100);
}
