//! The `TestApp` builder shared by every UI-level target.

use std::time::{Duration, SystemTime};
use tui::app::test_harness::{TestApp, TestAppBuilder};

/// Wall-clock time every app starts at, so output derived from the date
/// (timestamps, ages, day boundaries) is the same for every input and run.
const START_WALL_TIME: Duration = Duration::from_millis(1_742_567_823_000);

/// Builder for every UI-level fuzz target. Sessions are ephemeral so the
/// writer is claimed synchronously: a persistent writer reports status from a
/// background thread, which makes the same input pass or fail by timing.
/// Persistence has its own deterministic target, `store_state`.
pub fn app_builder() -> TestAppBuilder {
    TestApp::builder()
        .with_ephemeral(true)
        .with_wall_time(SystemTime::UNIX_EPOCH + START_WALL_TIME)
}
