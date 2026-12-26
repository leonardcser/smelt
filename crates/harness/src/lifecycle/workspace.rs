//! The directory a part of smelt works in, and what its config loads for there.

use smelt_core::prompt_inputs::PromptInputs;
use std::path::{Path, PathBuf};

/// What a generation loads for, besides the config itself.
pub(super) struct LuaInputs {
    pub cwd: PathBuf,
    pub project: smelt_worktree::ProjectContext,
    /// What a session's agent is told, and why reading it failed.
    pub prompt_inputs: Option<PromptInputs>,
    pub prompt_inputs_error: Option<String>,
}

pub(super) type LuaPreparation = std::sync::mpsc::Receiver<Result<LuaInputs, String>>;
pub(crate) type ProjectPreparation = std::sync::mpsc::Receiver<Result<PreparedProject, String>>;

/// The project of a directory, read off the caller's thread.
#[derive(Clone)]
pub struct PreparedProject {
    target: PathBuf,
    root: PathBuf,
    pub cwd: PathBuf,
    pub project: smelt_worktree::ProjectSnapshot,
}

impl PreparedProject {
    pub(super) fn load(target: PathBuf, root: PathBuf) -> Result<Self, String> {
        let cwd = std::fs::canonicalize(&target)
            .map_err(|error| format!("resolve cwd {}: {error}", target.display()))?;
        if !cwd.is_dir() {
            return Err(format!("cwd is not a directory: {}", cwd.display()));
        }
        let project = smelt_worktree::ProjectSnapshot::discover(&cwd, Some(&root));
        Ok(Self {
            target,
            root,
            cwd,
            project,
        })
    }

    /// Whether loading `target` again would produce these inputs.
    pub(crate) fn is_reusable_for(&self, target: &Path, root: &Path) -> bool {
        self.target == target
            && self.root == root
            && std::fs::canonicalize(target).is_ok_and(|cwd| cwd == self.cwd)
            && self.project.is_reusable()
    }

    pub(super) fn with_lua_inputs(
        self,
        mut prompt_inputs: Option<PromptInputs>,
        refresh_agent_inputs: bool,
    ) -> LuaInputs {
        let refreshed = prompt_inputs.as_mut().filter(|_| refresh_agent_inputs);
        let refreshed = refreshed.map(|inputs| inputs.refresh(&self.cwd));
        LuaInputs {
            cwd: self.cwd,
            project: self.project.context,
            prompt_inputs,
            prompt_inputs_error: refreshed.and_then(Result::err),
        }
    }
}

pub(super) fn prepare<T: Send + 'static>(
    wakeup: tokio::sync::mpsc::UnboundedSender<smelt_core::lua::Wakeup>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<std::sync::mpsc::Receiver<Result<T, String>>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("smelt-workspace-prepare".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err("workspace preparation worker panicked".into()));
            let _ = tx.send(result);
            let _ = wakeup.send(smelt_core::lua::Wakeup::Work);
        })
        .map_err(|error| format!("prepare workspace: {error}"))?;
    Ok(rx)
}

/// The directory the process occupies, to return to later. The open handle
/// reaches it even after it was renamed or deleted; the path is the fallback.
struct ProcessDirectory {
    #[cfg(unix)]
    handle: Option<std::fs::File>,
    path: Option<PathBuf>,
}

impl ProcessDirectory {
    fn current() -> Self {
        Self {
            #[cfg(unix)]
            handle: std::fs::File::open(".").ok(),
            path: std::env::current_dir().ok(),
        }
    }

    fn enter(&self) {
        #[cfg(unix)]
        if let Some(handle) = &self.handle {
            use std::os::fd::AsRawFd;

            // SAFETY: `handle` keeps the descriptor open for the call.
            if unsafe { libc::fchdir(handle.as_raw_fd()) } == 0 {
                return;
            }
        }
        if let Some(path) = &self.path {
            let _ = std::env::set_current_dir(path);
        }
    }
}

pub(super) struct StagedCwd {
    previous_directory: ProcessDirectory,
    previous_pwd: Option<std::ffi::OsString>,
    cwd: PathBuf,
    committed: bool,
}

impl StagedCwd {
    pub(super) fn stage(path: PathBuf) -> Result<Self, String> {
        let previous_directory = ProcessDirectory::current();
        let previous_pwd = std::env::var_os("PWD");
        std::env::set_current_dir(&path)
            .map_err(|error| format!("set cwd {}: {error}", path.display()))?;
        let cwd = std::env::current_dir().unwrap_or(path);
        std::env::set_var("PWD", &cwd);
        Ok(Self {
            previous_directory,
            previous_pwd,
            cwd,
            committed: false,
        })
    }

    /// Stays in the new directory.
    pub(super) fn commit(mut self) -> PathBuf {
        self.committed = true;
        self.cwd.clone()
    }
}

impl Drop for StagedCwd {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.previous_directory.enter();
        match &self.previous_pwd {
            Some(pwd) => std::env::set_var("PWD", pwd),
            None => std::env::remove_var("PWD"),
        }
    }
}

/// The directory a part of smelt works in.
pub struct Workspace {
    cwd: String,
    #[cfg(unix)]
    cwd_directory: Option<std::fs::File>,
}

impl Workspace {
    pub fn new(cwd: String) -> Self {
        Self {
            #[cfg(unix)]
            cwd_directory: std::fs::File::open(&cwd).ok(),
            cwd,
        }
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn cwd_path(&self) -> &Path {
        Path::new(&self.cwd)
    }

    pub(super) fn install_cwd(&mut self, cwd: PathBuf) {
        #[cfg(unix)]
        {
            self.cwd_directory = std::fs::File::open(&cwd).ok();
        }
        self.cwd = cwd.to_string_lossy().into_owned();
    }

    /// Where the process is, if its directory was renamed since.
    pub(super) fn renamed_process_cwd(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let cwd = std::env::current_dir().ok()?;
            if cwd == self.cwd_path() {
                return None;
            }
            // A rename changes the path, not the directory the process occupies.
            // Keep a handle so a replacement at the old path cannot be mistaken
            // for the workspace, and never adopt an unrelated process cwd.
            let previous = self.cwd_directory.as_ref()?.metadata().ok()?;
            let current = std::fs::metadata(&cwd).ok()?;
            if previous.dev() == current.dev() && previous.ino() == current.ino() {
                return Some(cwd);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_cwd_transition_rolls_back_when_not_committed() {
        let target = tempfile::TempDir::new().unwrap();
        let _environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let original_cwd = std::env::current_dir().unwrap();
        let original_pwd = std::env::var_os("PWD");
        let target = std::fs::canonicalize(target.path()).unwrap();

        {
            let _staged = StagedCwd::stage(target.clone()).unwrap();
            assert_eq!(std::env::current_dir().unwrap(), target);
            assert_eq!(std::env::var_os("PWD").as_deref(), Some(target.as_os_str()));
        }

        assert_eq!(std::env::current_dir().unwrap(), original_cwd);
        assert_eq!(std::env::var_os("PWD"), original_pwd);
    }

    #[cfg(unix)]
    #[test]
    fn renamed_process_cwd_tracks_directory_identity_not_path_existence() {
        let _environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let original_parent = root_path.join("original");
        let renamed_parent = root_path.join("renamed");
        let original = original_parent.join("child");
        let renamed = renamed_parent.join("child");
        std::fs::create_dir_all(&original).unwrap();
        std::env::set_current_dir(&original).unwrap();
        let mut workspace = Workspace::new(original.to_string_lossy().into_owned());
        assert!(workspace.renamed_process_cwd().is_none());

        std::fs::rename(&original_parent, &renamed_parent).unwrap();
        std::fs::create_dir_all(&original).unwrap();
        assert_eq!(workspace.renamed_process_cwd(), Some(renamed.clone()));

        std::env::set_current_dir(&original).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());
        std::env::set_current_dir(&root_path).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());

        workspace.install_cwd(original.clone());
        std::env::set_current_dir(&renamed).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());
        std::env::set_current_dir(&original).unwrap();
        let moved_again = root_path.join("moved-again");
        std::fs::rename(&original, &moved_again).unwrap();
        assert_eq!(workspace.renamed_process_cwd(), Some(moved_again.clone()));

        std::fs::remove_dir(&moved_again).unwrap();
        assert!(workspace.renamed_process_cwd().is_none());
        std::env::set_current_dir(&root_path).unwrap();
    }
}
