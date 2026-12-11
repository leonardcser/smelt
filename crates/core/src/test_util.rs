#![cfg(test)]
//! Test-only helpers.

use std::path::Path;

pub fn xdg_state_guard() -> smelt_test_support::ProcessEnvironmentGuard {
    smelt_test_support::ProcessEnvironmentGuard::capture()
}

pub fn isolate_xdg_state(tmp: &Path) -> smelt_test_support::ProcessEnvironmentGuard {
    let guard = xdg_state_guard();
    guard.set_var("XDG_STATE_HOME", tmp);
    guard
}
