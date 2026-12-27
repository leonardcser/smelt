//! The `ssh` of Windows cannot share a connection.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Sessions,
    Programs,
}

pub(crate) fn options(_: Lane, _: &str) -> Vec<String> {
    Vec::new()
}

/// Whether the config of the user alone says how to share it.
pub(crate) fn by_user(_: &str) -> bool {
    true
}
