//! What tests of a session or a UI need outside an async runtime.

use std::sync::OnceLock;
use tokio::runtime::{EnterGuard, Handle};

/// Enters a runtime that all tests of the process share, unless the caller
/// runs in one.
pub fn enter_runtime() -> Option<EnterGuard<'static>> {
    Handle::try_current().is_err().then(|| shared().enter())
}

fn shared() -> &'static Handle {
    static HANDLE: OnceLock<Handle> = OnceLock::new();
    HANDLE.get_or_init(|| {
        let (publish, handle) = std::sync::mpsc::sync_channel(1);
        let serve = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the test runtime");
            publish
                .send(runtime.handle().clone())
                .expect("publish the test runtime");
            runtime.block_on(std::future::pending::<()>());
        };
        std::thread::Builder::new()
            .name("smelt-harness-async".into())
            .spawn(serve)
            .expect("start the test runtime");
        handle.recv().expect("receive the test runtime")
    })
}
