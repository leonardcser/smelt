pub mod path;
pub mod runtime_dir;
mod user_config;

pub use user_config::UserConfig;

use std::path::{Path, PathBuf};

const APP_NAME: &str = "smelt";

/// Expand a leading `~` or `~/` to the user's home directory.
/// Non-tilde paths are returned as-is.
pub fn expand_tilde(p: &Path) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~") {
        home_dir().join(rest)
    } else {
        p.to_path_buf()
    }
}

/// Replace a leading home directory prefix with `~`.
/// Paths outside the home directory are returned as-is.
pub fn collapse_tilde(p: &Path) -> PathBuf {
    collapse_tilde_from(p, &home_dir())
}

pub fn collapse_tilde_from(p: &Path, home: &Path) -> PathBuf {
    if let Ok(rest) = p.strip_prefix(home) {
        PathBuf::from("~").join(rest)
    } else {
        p.to_path_buf()
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn xdg_app_dir(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|root| root.join(APP_NAME))
}

/// The process's working directory. A deleted directory still answers with the
/// path it had, so callers can name it instead of working in `.`.
pub fn process_cwd() -> PathBuf {
    std::env::current_dir()
        .ok()
        .or_else(deleted_process_cwd)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(target_os = "linux")]
fn deleted_process_cwd() -> Option<PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let link = std::fs::read_link("/proc/self/cwd").ok()?;
    let path = link.as_os_str().as_bytes().strip_suffix(b" (deleted)")?;
    Some(std::ffi::OsString::from_vec(path.to_vec()).into())
}

/// `PWD` is only a hint: a parent may have left it at another directory. One
/// that still exists is not the deleted directory.
#[cfg(not(target_os = "linux"))]
fn deleted_process_cwd() -> Option<PathBuf> {
    std::env::var_os("PWD")
        .map(PathBuf::from)
        .filter(|pwd| pwd.is_absolute() && !pwd.exists())
}

pub fn config_dir() -> PathBuf {
    xdg_app_dir("XDG_CONFIG_HOME").unwrap_or_else(default_config_dir)
}

pub fn state_dir() -> PathBuf {
    xdg_app_dir("XDG_STATE_HOME").unwrap_or_else(default_state_dir)
}

pub fn cache_dir() -> PathBuf {
    xdg_app_dir("XDG_CACHE_HOME").unwrap_or_else(default_cache_dir)
}

pub fn data_dir() -> PathBuf {
    xdg_app_dir("XDG_DATA_HOME").unwrap_or_else(default_data_dir)
}

/// Where providers' credentials live.
pub fn auth_dir() -> PathBuf {
    state_dir().join("auth")
}

/// Where a provider's credentials live, such as `codex.json`.
pub fn auth_path(file: &str) -> PathBuf {
    auth_dir().join(file)
}

/// Where a provider's model list is cached, such as `codex.json`.
pub fn model_cache_path(file: &str) -> PathBuf {
    cache_dir().join("models").join(file)
}

#[cfg(windows)]
fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"))
        .join(APP_NAME)
}

#[cfg(not(windows))]
fn default_config_dir() -> PathBuf {
    home_dir().join(".config").join(APP_NAME)
}

#[cfg(windows)]
fn default_state_dir() -> PathBuf {
    windows_local_app_dir().join("state")
}

#[cfg(not(windows))]
fn default_state_dir() -> PathBuf {
    home_dir().join(".local").join("state").join(APP_NAME)
}

#[cfg(windows)]
fn default_cache_dir() -> PathBuf {
    windows_local_app_dir().join("cache")
}

#[cfg(not(windows))]
fn default_cache_dir() -> PathBuf {
    home_dir().join(".cache").join(APP_NAME)
}

#[cfg(windows)]
fn default_data_dir() -> PathBuf {
    windows_local_app_dir().join("data")
}

#[cfg(not(windows))]
fn default_data_dir() -> PathBuf {
    home_dir().join(".local").join("share").join(APP_NAME)
}

#[cfg(windows)]
fn windows_local_app_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| home_dir().join("AppData").join("Local"))
        .join(APP_NAME)
}

/// `root` as a workspace boundary, or `None` when it is too broad.
pub fn workspace_boundary(root: PathBuf) -> Option<PathBuf> {
    (!is_broad_root(&root)).then_some(root)
}

/// Whether `root` is `/`, `~`, or a parent of `~`: too broad to treat as a
/// workspace.
pub fn is_broad_root(root: &Path) -> bool {
    let home = home_dir();
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    root.parent().is_none() || home.starts_with(root)
}

/// Replace `path` with `bytes` atomically, creating parent directories.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    write_atomic_with(path, |file| file.write_all(bytes))
}

/// Replace `path` atomically with what `write` puts in a temporary file next
/// to it, creating parent directories. Readers see the old or the new content,
/// never a mix. The new file keeps the permissions of the file it replaces.
pub fn write_atomic_with(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    replace(path, permissions, write)
}

/// Replace `path` atomically with `bytes`, creating parent directories. On
/// unix only the owner can access the new file, from its creation on and
/// whatever the permissions of the file it replaces. A symbolic link stays,
/// and its target is replaced.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::{ErrorKind, Write};

    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        Some(std::fs::Permissions::from_mode(0o600))
    };
    #[cfg(not(unix))]
    let permissions = None;

    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match replace(&path, permissions.clone(), |file| file.write_all(bytes)) {
        // A mount point, such as a file bound into a container, can only be
        // rewritten in place.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::ResourceBusy | ErrorKind::CrossesDevices
            ) =>
        {
            let mut file = std::fs::OpenOptions::new().write(true).open(&path)?;
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            file.set_len(0)?;
            file.write_all(bytes)?;
            file.sync_all()
        }
        result => result,
    }
}

fn replace(
    path: &Path,
    permissions: Option<std::fs::Permissions>,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    let temporary = stage_write(dir, permissions, write)?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Finish writing beside the destination before publishing it. Callers
/// with revision or no-clobber conditions check them at commit time.
pub fn stage_write(
    dir: &Path,
    permissions: Option<std::fs::Permissions>,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".smelt-").suffix(".tmp");
    #[cfg(unix)]
    if permissions.is_none() {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder.tempfile_in(dir)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    write(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn expand_tilde_home_prefix() {
        let home = home_dir();
        assert_eq!(expand_tilde(Path::new("~/foo/bar")), home.join("foo/bar"));
    }

    #[test]
    #[serial]
    fn expand_tilde_bare() {
        let home = home_dir();
        assert_eq!(expand_tilde(Path::new("~")), home);
    }

    #[test]
    fn expand_tilde_leaves_other_paths_unchanged() {
        for path in ["/usr/local/bin", "foo/bar"] {
            assert_eq!(expand_tilde(Path::new(path)), PathBuf::from(path));
        }
    }

    #[test]
    #[serial]
    fn collapse_tilde_under_home() {
        let home = home_dir();
        let p = home.join("projects/rust");
        assert_eq!(collapse_tilde(&p), PathBuf::from("~/projects/rust"));
    }

    #[test]
    #[serial]
    fn collapse_tilde_home_itself() {
        let home = home_dir();
        assert_eq!(collapse_tilde(&home), PathBuf::from("~"));
    }

    #[test]
    fn collapse_tilde_outside_home() {
        assert_eq!(
            collapse_tilde(Path::new("/tmp/foo")),
            PathBuf::from("/tmp/foo")
        );
    }

    #[test]
    #[serial]
    fn roundtrip_expand_collapse() {
        let original = Path::new("~/syncthing/vault");
        let expanded = expand_tilde(original);
        let collapsed = collapse_tilde(&expanded);
        assert_eq!(collapsed, original);
    }

    #[test]
    fn atomic_write_keeps_original_on_partial_failure() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, b"original").unwrap();
        let result = write_atomic_with(&path, |file| {
            file.write_all(b"partial")?;
            Err(std::io::Error::other("out of space"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_replaces_cache_without_leaving_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        std::fs::write(&path, b"old").unwrap();

        write_atomic(&path, b"new").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_permissions_of_replaced_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.sh");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();

        write_atomic(&path, b"new").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
    }

    #[cfg(unix)]
    #[test]
    fn private_write_replaces_a_readable_file_with_an_owner_only_one() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut opened_while_readable = std::fs::File::open(&path).unwrap();

        write_private(&path, b"secret").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        let mut seen = String::new();
        opened_while_readable.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn private_write_keeps_a_symbolic_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        let link = dir.path().join("link.json");
        std::fs::write(&target, b"old").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_private(&link, b"new").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
    }

    // ---- XDG-based dir helpers ----

    fn with_env<F: FnOnce()>(vars: &[(&str, Option<&str>)], f: F) {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        for (name, value) in vars {
            match value {
                Some(value) => environment.set_var(name, value),
                None => environment.remove_var(name),
            }
        }
        f();
    }

    #[test]
    #[serial]
    fn home_dir_uses_home_env_when_set() {
        with_env(&[("HOME", Some("/tmp/test-home-abc"))], || {
            assert_eq!(home_dir(), PathBuf::from("/tmp/test-home-abc"));
        });
    }

    #[test]
    #[serial]
    fn home_dir_uses_platform_home_when_home_unset() {
        with_env(&[("HOME", None)], || {
            assert_eq!(
                home_dir(),
                dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
            );
        });
    }

    #[test]
    #[serial]
    fn empty_xdg_overrides_are_ignored() {
        with_env(
            &[
                ("XDG_CONFIG_HOME", Some("")),
                ("XDG_STATE_HOME", Some("")),
                ("XDG_CACHE_HOME", Some("")),
                ("XDG_DATA_HOME", Some("")),
                ("HOME", Some("/tmp/h")),
            ],
            || {
                assert_ne!(config_dir(), PathBuf::from("smelt"));
                assert_ne!(state_dir(), PathBuf::from("smelt"));
                assert_ne!(cache_dir(), PathBuf::from("smelt"));
                assert_ne!(data_dir(), PathBuf::from("smelt"));
            },
        );
    }

    #[test]
    #[serial]
    fn config_dir_uses_xdg_config_home_when_set() {
        with_env(&[("XDG_CONFIG_HOME", Some("/tmp/xdg-config"))], || {
            assert_eq!(config_dir(), PathBuf::from("/tmp/xdg-config/smelt"));
        });
    }

    #[cfg(not(windows))]
    #[test]
    #[serial]
    fn config_dir_falls_back_to_home_dot_config_when_xdg_unset() {
        with_env(
            &[("XDG_CONFIG_HOME", None), ("HOME", Some("/tmp/h"))],
            || {
                assert_eq!(config_dir(), PathBuf::from("/tmp/h/.config/smelt"));
            },
        );
    }

    #[test]
    #[serial]
    fn state_dir_uses_xdg_state_home_when_set() {
        with_env(&[("XDG_STATE_HOME", Some("/tmp/state"))], || {
            assert_eq!(state_dir(), PathBuf::from("/tmp/state/smelt"));
        });
    }

    #[cfg(not(windows))]
    #[test]
    #[serial]
    fn state_dir_falls_back_to_home_local_state_when_xdg_unset() {
        with_env(
            &[("XDG_STATE_HOME", None), ("HOME", Some("/tmp/h"))],
            || {
                assert_eq!(state_dir(), PathBuf::from("/tmp/h/.local/state/smelt"));
            },
        );
    }

    #[test]
    #[serial]
    fn cache_dir_uses_xdg_cache_home_when_set() {
        with_env(&[("XDG_CACHE_HOME", Some("/tmp/cache"))], || {
            assert_eq!(cache_dir(), PathBuf::from("/tmp/cache/smelt"));
        });
    }

    #[cfg(not(windows))]
    #[test]
    #[serial]
    fn cache_dir_falls_back_to_home_cache_when_xdg_unset() {
        with_env(
            &[("XDG_CACHE_HOME", None), ("HOME", Some("/tmp/h"))],
            || {
                assert_eq!(cache_dir(), PathBuf::from("/tmp/h/.cache/smelt"));
            },
        );
    }

    #[test]
    #[serial]
    fn data_dir_uses_xdg_data_home_when_set() {
        with_env(&[("XDG_DATA_HOME", Some("/tmp/data"))], || {
            assert_eq!(data_dir(), PathBuf::from("/tmp/data/smelt"));
        });
    }

    #[cfg(not(windows))]
    #[test]
    #[serial]
    fn data_dir_falls_back_to_home_local_share_when_xdg_unset() {
        with_env(&[("XDG_DATA_HOME", None), ("HOME", Some("/tmp/h"))], || {
            assert_eq!(data_dir(), PathBuf::from("/tmp/h/.local/share/smelt"));
        });
    }

    #[cfg(windows)]
    #[test]
    #[serial]
    fn directories_use_windows_known_folders_without_xdg_or_home() {
        with_env(
            &[
                ("HOME", None),
                ("XDG_CONFIG_HOME", None),
                ("XDG_STATE_HOME", None),
                ("XDG_CACHE_HOME", None),
                ("XDG_DATA_HOME", None),
            ],
            || {
                let home = home_dir();
                let roaming =
                    dirs::config_dir().unwrap_or_else(|| home.join("AppData").join("Roaming"));
                let local =
                    dirs::data_local_dir().unwrap_or_else(|| home.join("AppData").join("Local"));

                let local_app = local.join("smelt");
                assert_eq!(config_dir(), roaming.join("smelt"));
                assert_eq!(state_dir(), local_app.join("state"));
                assert_eq!(cache_dir(), local_app.join("cache"));
                assert_eq!(data_dir(), local_app.join("data"));
            },
        );
    }

    #[test]
    #[serial]
    fn broad_roots_are_filesystem_root_home_and_its_parents() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let home = base.join("home");
        std::fs::create_dir(&home).unwrap();
        with_env(&[("HOME", Some(home.to_str().unwrap()))], || {
            for root in [Path::new("/"), base.as_path(), home.as_path()] {
                assert!(is_broad_root(root), "{root:?}");
                assert_eq!(workspace_boundary(root.to_path_buf()), None);
            }
            let project = home.join("project");
            assert!(!is_broad_root(&project));
            assert_eq!(workspace_boundary(project.clone()), Some(project));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial]
    fn process_cwd_names_a_deleted_directory() {
        let original = std::env::current_dir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let gone = std::fs::canonicalize(root.path()).unwrap().join("gone");
        std::fs::create_dir(&gone).unwrap();
        std::env::set_current_dir(&gone).unwrap();
        std::fs::remove_dir(&gone).unwrap();
        let cwd = process_cwd();
        std::env::set_current_dir(original).unwrap();
        assert_eq!(cwd, gone);
    }
}
