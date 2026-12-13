//! Path manipulation primitives. These avoid touching the filesystem except for
//! `canonical`; `expand` reads process environment variables and the home dir.

use std::path::{Component, Path, PathBuf};

/// Collapse `.` and `..` components without touching the filesystem.
/// Leading `..` against a relative root are preserved (matches
/// `cargo`-style normalization, not `std::fs::canonicalize`). For
/// absolute paths, `..` past the root is dropped.
pub fn normalize(input: impl AsRef<Path>) -> PathBuf {
    let path = input.as_ref();
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => {
                out.push(p.as_os_str());
            }
            Component::RootDir => {
                out.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let pop = out
                    .components()
                    .next_back()
                    .is_some_and(|c| matches!(c, Component::Normal(_)));
                if pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
            }
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn canonical(input: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(input)
}

/// Resolve a runtime path against an explicit cwd and home directory without
/// touching the filesystem. A leading `~` is expanded, relative paths are
/// joined to `cwd`, and redundant components are normalized.
pub fn resolve_from(
    input: impl AsRef<Path>,
    cwd: impl AsRef<Path>,
    home: impl AsRef<Path>,
) -> PathBuf {
    let input = input.as_ref();
    let expanded = input
        .strip_prefix("~")
        .map_or_else(|_| input.to_path_buf(), |rest| home.as_ref().join(rest));
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        cwd.as_ref().join(expanded)
    };
    normalize(absolute)
}

/// Compute `target` relative to `base` (pure arithmetic, no symlink resolution).
/// Uses `..` when `target` is outside `base`. Both inputs are normalized first.
pub fn relative(base: impl AsRef<Path>, target: impl AsRef<Path>) -> PathBuf {
    let base = normalize(base.as_ref());
    let target = normalize(target.as_ref());

    let mut base_iter = base.components().peekable();
    let mut target_iter = target.components().peekable();

    while base_iter.peek().is_some() && base_iter.peek() == target_iter.peek() {
        base_iter.next();
        target_iter.next();
    }

    let mut out = PathBuf::new();
    for component in base_iter {
        if matches!(component, Component::Normal(_) | Component::ParentDir) {
            out.push("..");
        }
    }
    for component in target_iter {
        out.push(component.as_os_str());
    }

    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Expand config-path syntax without touching the filesystem: leading `~`,
/// `$VAR`, `${VAR}`, `${VAR:-default}` and `$$` for a literal `$`. This does
/// not invoke a shell, expand globs, or canonicalize symlinks.
pub fn expand(input: impl AsRef<Path>) -> Result<PathBuf, String> {
    let home = crate::home_dir();
    expand_with(input.as_ref(), &home, |name| std::env::var(name).ok())
}

/// Expand config-path syntax using an explicit runtime home. Environment
/// variables still come from the process environment, except `HOME`, which is
/// always the supplied runtime home.
pub fn expand_from(input: impl AsRef<Path>, home: &Path) -> Result<PathBuf, String> {
    expand_with(input.as_ref(), home, |name| {
        if name == "HOME" {
            Some(home.to_string_lossy().into_owned())
        } else {
            std::env::var(name).ok()
        }
    })
}

fn expand_with(
    input: &Path,
    home: &Path,
    var: impl Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let raw = input.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    let rest = match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(std::path::is_separator) => {
            out.push_str(&home.to_string_lossy());
            rest
        }
        _ => raw.as_ref(),
    };
    expand_vars(rest, &mut out, &var)?;
    Ok(normalize(Path::new(&out)))
}

fn expand_vars(
    mut rest: &str,
    out: &mut String,
    var: &impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let lookup = |name: &str, default: Option<&str>| match (var(name), default) {
        (Some(value), _) => Ok(value),
        (None, Some(default)) => Ok(default.to_owned()),
        (None, None) => Err(format!("environment variable {name} is not set")),
    };
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(tail) = after.strip_prefix('$') {
            out.push('$');
            rest = tail;
        } else if let Some(braced) = after.strip_prefix('{') {
            let parsed = braced.find('}').and_then(|close| {
                let body = &braced[..close];
                let (name, default) = match body.split_once(":-") {
                    Some((name, default)) => (name, Some(default)),
                    None => (body, None),
                };
                is_var_name(name).then_some((name, default, &braced[close + 1..]))
            });
            match parsed {
                Some((name, default, tail)) => {
                    out.push_str(&lookup(name, default)?);
                    rest = tail;
                }
                None => {
                    out.push('$');
                    rest = after;
                }
            }
        } else {
            let len = after.find(|c: char| !is_var_char(c)).unwrap_or(after.len());
            if len == 0 {
                out.push('$');
            } else {
                out.push_str(&lookup(&after[..len], None)?);
            }
            rest = &after[len..];
        }
    }
    out.push_str(rest);
    Ok(())
}

fn is_var_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_var_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_var_char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_collapses_curdir_and_parent() {
        assert_eq!(normalize("a/./b"), PathBuf::from("a/b"));
        assert_eq!(normalize("a/b/../c"), PathBuf::from("a/c"));
        assert_eq!(normalize("./a"), PathBuf::from("a"));
        assert_eq!(normalize(""), PathBuf::from("."));
    }

    #[test]
    fn normalize_keeps_leading_parent_for_relative() {
        assert_eq!(normalize("../a"), PathBuf::from("../a"));
        assert_eq!(normalize("../../a"), PathBuf::from("../../a"));
    }

    #[test]
    fn normalize_drops_parent_past_root_on_absolute() {
        assert_eq!(normalize("/a/../../b"), PathBuf::from("/b"));
    }

    #[test]
    fn resolve_runtime_path_uses_explicit_cwd_and_home() {
        assert_eq!(
            resolve_from(
                "../sibling/./project",
                "/workspace/current",
                "/runtime/home"
            ),
            PathBuf::from("/workspace/sibling/project")
        );
        assert_eq!(
            resolve_from("~/project/../other", "/workspace/current", "/runtime/home"),
            PathBuf::from("/runtime/home/other")
        );
        assert_eq!(
            resolve_from("/absolute/../target", "/workspace/current", "/runtime/home"),
            PathBuf::from("/target")
        );
    }

    #[test]
    fn resolve_runtime_path_only_expands_a_tilde_component() {
        assert_eq!(
            resolve_from("~other/project", "/workspace", "/runtime/home"),
            PathBuf::from("/workspace/~other/project")
        );
        assert_eq!(
            resolve_from("$HOME/project", "/workspace", "/runtime/home"),
            PathBuf::from("/workspace/$HOME/project")
        );
    }

    #[test]
    fn relative_walks_up_when_target_outside_base() {
        assert_eq!(relative("/a/b/c", "/a/d/e"), PathBuf::from("../../d/e"));
    }

    #[test]
    fn relative_descends_when_target_inside_base() {
        assert_eq!(relative("/a/b", "/a/b/c/d"), PathBuf::from("c/d"));
    }

    #[test]
    fn relative_same_path_is_dot() {
        assert_eq!(relative("/a/b", "/a/b"), PathBuf::from("."));
    }

    #[test]
    fn expand_config_path_expands_home() {
        let _environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let home = crate::home_dir();
        assert_eq!(expand("~").unwrap(), home);
        assert_eq!(expand("~/projects").unwrap(), home.join("projects"));
    }

    #[test]
    fn expand_config_path_expands_home_and_env() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        environment.set_var("SMELT_PATH_TEST_ROOT", "/tmp/smelt-path-test");
        assert_eq!(
            expand("$SMELT_PATH_TEST_ROOT/foo/../bar").unwrap(),
            PathBuf::from("/tmp/smelt-path-test/bar")
        );
        assert_eq!(
            expand("${SMELT_PATH_TEST_ROOT}/nested").unwrap(),
            PathBuf::from("/tmp/smelt-path-test/nested")
        );
    }

    #[test]
    fn expand_config_path_errors_for_missing_env() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        environment.remove_var("SMELT_PATH_TEST_MISSING");
        let err = expand("$SMELT_PATH_TEST_MISSING/worktrees").unwrap_err();
        assert!(err.contains("SMELT_PATH_TEST_MISSING"));
    }

    #[test]
    fn expand_config_path_handles_defaults_and_literal_dollars() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        environment.set_var("SMELT_PATH_TEST_ROOT", "/tmp/smelt-path-test");
        environment.remove_var("SMELT_PATH_TEST_MISSING");
        assert_eq!(
            expand("${SMELT_PATH_TEST_MISSING:-/fallback}/a").unwrap(),
            PathBuf::from("/fallback/a")
        );
        assert_eq!(
            expand("${SMELT_PATH_TEST_ROOT:-/fallback}/a").unwrap(),
            PathBuf::from("/tmp/smelt-path-test/a")
        );
        assert_eq!(
            expand("/a/$$b/$/${}/c$").unwrap(),
            PathBuf::from("/a/$b/$/${}/c$")
        );
        assert_eq!(expand("~other/x").unwrap(), PathBuf::from("~other/x"));
    }

    #[test]
    fn expand_from_uses_runtime_home_for_tilde_and_home_var() {
        let home = Path::new("/runtime/home");
        assert_eq!(
            expand_from("~/a", home).unwrap(),
            PathBuf::from("/runtime/home/a")
        );
        assert_eq!(
            expand_from("$HOME/b", home).unwrap(),
            PathBuf::from("/runtime/home/b")
        );
    }

    #[test]
    fn expand_config_path_is_passthrough_for_non_expanding_paths() {
        assert_eq!(expand("/etc").unwrap(), PathBuf::from("/etc"));
        assert_eq!(
            expand("relative/path").unwrap(),
            PathBuf::from("relative/path")
        );
    }
}
