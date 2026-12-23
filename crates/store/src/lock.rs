use std::fs::{self, File};

use crate::error::{Result, StoreError};
use crate::Store;

/// Exclusive ownership of one session across processes. The OS releases it when
/// the process exits, however it exits.
#[derive(Debug)]
pub(crate) struct SessionLock {
    file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // A concurrently spawned child can hold the same open file description
        // until exec. Release ownership now rather than on the last close.
        let _ = self.file.unlock();
    }
}

impl SessionLock {
    pub(crate) fn acquire(store: &Store, session_id: &str) -> Result<Self> {
        if session_id.is_empty()
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(StoreError::Integrity(format!(
                "invalid session id {session_id:?}"
            )));
        }
        let dir = store.locks_dir();
        crate::db::create_private_dir_all(&dir)?;
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(dir.join(format!("{session_id}.lock")))?;
        for attempt in 0.. {
            match file.try_lock() {
                Ok(()) => break,
                // [`is_held`] holds the lock for an instant.
                Err(fs::TryLockError::WouldBlock) if attempt < PROBE_RETRIES => {
                    std::thread::sleep(PROBE_WAIT);
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(StoreError::Owned {
                        session_id: session_id.to_owned(),
                    })
                }
                Err(fs::TryLockError::Error(error)) => return Err(StoreError::Io(error)),
            }
        }
        Ok(Self { file })
    }
}

const PROBE_RETRIES: u32 = 5;
const PROBE_WAIT: std::time::Duration = std::time::Duration::from_millis(2);

/// Whether a process owns `session_id` now. An unreadable lock counts as held.
pub(crate) fn is_held(store: &Store, session_id: &str) -> bool {
    match File::open(store.locks_dir().join(format!("{session_id}.lock"))) {
        Ok(file) => {
            let held = file.try_lock_shared().is_err();
            let _ = file.unlock();
            held
        }
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(all(test, unix))]
#[test]
fn ownership_ends_when_writer_drops_even_with_an_inherited_descriptor() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let lock = SessionLock::acquire(&store, "session").unwrap();
    let _inherited = lock.file.try_clone().unwrap();
    assert!(matches!(
        SessionLock::acquire(&store, "session"),
        Err(StoreError::Owned { .. })
    ));
    assert!(is_held(&store, "session"));
    drop(lock);
    assert!(!is_held(&store, "session"));
    SessionLock::acquire(&store, "session").unwrap();
}
