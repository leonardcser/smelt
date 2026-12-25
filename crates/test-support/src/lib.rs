pub mod bench;
pub mod checks;
pub mod http;
pub mod wait;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static PROCESS_ENVIRONMENT_LOCK: Mutex<()> = Mutex::new(());

/// Exclusive access to process-wide environment variables and the current directory.
///
/// Every mutation is restored when the guard is dropped. Tests should keep one guard
/// for the complete lifetime of code that may read the modified process state.
pub struct ProcessEnvironmentGuard {
    original_cwd: PathBuf,
    original_pwd: Option<OsString>,
    original_variables: RefCell<Vec<(OsString, Option<OsString>)>>,
    _lock: MutexGuard<'static, ()>,
}

impl ProcessEnvironmentGuard {
    pub fn capture() -> Self {
        let lock = PROCESS_ENVIRONMENT_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Self {
            original_cwd: std::env::current_dir().expect("capture process cwd"),
            original_pwd: std::env::var_os("PWD"),
            original_variables: RefCell::new(Vec::new()),
            _lock: lock,
        }
    }

    pub fn set_var(&self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) {
        let name = name.as_ref();
        self.remember_var(name);
        std::env::set_var(name, value);
    }

    pub fn remove_var(&self, name: impl AsRef<OsStr>) {
        let name = name.as_ref();
        self.remember_var(name);
        std::env::remove_var(name);
    }

    pub fn set_current_dir(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        std::env::set_current_dir(path)
    }

    fn remember_var(&self, name: &OsStr) {
        let mut originals = self.original_variables.borrow_mut();
        if originals.iter().any(|(recorded, _)| recorded == name) {
            return;
        }
        originals.push((name.to_os_string(), std::env::var_os(name)));
    }
}

impl Drop for ProcessEnvironmentGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.original_cwd);
        for (name, value) in self.original_variables.get_mut().drain(..).rev() {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        match &self.original_pwd {
            Some(pwd) => std::env::set_var("PWD", pwd),
            None => std::env::remove_var("PWD"),
        }
    }
}

/// A fresh directory outside every path in `temp_dirs`, for tests whose
/// permission or sandbox rules treat temp directories differently. It is in
/// the workspace `target` directory, or in `$HOME` when the checkout itself is
/// in a temp directory. `None` when neither is outside them.
pub fn tempdir_outside(temp_dirs: &[PathBuf]) -> Option<tempfile::TempDir> {
    let temp_dirs: Vec<PathBuf> = temp_dirs
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .collect();
    let target = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target"));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    [Some(target), home]
        .into_iter()
        .flatten()
        .filter_map(|candidate| candidate.canonicalize().ok())
        .find(|candidate| !temp_dirs.iter().any(|temp| candidate.starts_with(temp)))
        .and_then(|parent| tempfile::tempdir_in(parent).ok())
}

/// Holds a task at the point it completes until the test releases it.
pub struct CompletionControl {
    started: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
}

pub struct ControlledCompletion<T> {
    result: T,
    started: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

pub fn controlled_completion<T>(result: T) -> (CompletionControl, ControlledCompletion<T>) {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    (
        CompletionControl {
            started: started_rx,
            release: release_tx,
        },
        ControlledCompletion {
            result,
            started: started_tx,
            release: release_rx,
        },
    )
}

impl CompletionControl {
    pub async fn wait_started(self) -> tokio::sync::oneshot::Sender<()> {
        let _ = self.started.await;
        self.release
    }
}

impl<T> ControlledCompletion<T> {
    pub async fn complete(self) -> T {
        let _ = self.started.send(());
        let _ = self.release.await;
        self.result
    }
}

#[cfg(test)]
mod tests {
    use super::{tempdir_outside, ProcessEnvironmentGuard};

    #[test]
    fn restores_variables_and_current_directory() {
        const NAME: &str = "SMELT_TEST_SUPPORT_RESTORE";
        let original_value = std::env::var_os(NAME);
        let original_cwd = std::env::current_dir().unwrap();
        let original_pwd = std::env::var_os("PWD");
        let dir = std::env::temp_dir();
        {
            let guard = ProcessEnvironmentGuard::capture();
            guard.set_var(NAME, "changed");
            guard.set_current_dir(&dir).unwrap();
            std::env::set_var("PWD", &dir);
            assert_eq!(std::env::var(NAME).as_deref(), Ok("changed"));
            assert_eq!(std::env::current_dir().unwrap(), dir);
        }
        assert_eq!(std::env::var_os(NAME), original_value);
        assert_eq!(std::env::current_dir().unwrap(), original_cwd);
        assert_eq!(std::env::var_os("PWD"), original_pwd);
    }

    #[test]
    fn tempdir_outside_avoids_the_given_directories() {
        let temp = tempfile::tempdir().unwrap();
        let dir = tempdir_outside(&[temp.path().to_path_buf()]).unwrap();
        assert!(!dir.path().starts_with(temp.path()));

        let target = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target"));
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let everywhere: Vec<_> = [Some(target.to_path_buf()), home]
            .into_iter()
            .flatten()
            .collect();
        assert!(tempdir_outside(&everywhere).is_none());
    }
}
