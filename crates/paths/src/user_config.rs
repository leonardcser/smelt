use std::path::{Path, PathBuf};

/// The user config a session loads, chosen at launch by `--config` or
/// `--clean`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserConfig {
    /// A config directory: `early.lua`, `init.lua`, the `lua/` modules,
    /// `packages/`, `commands/`, `skills/` and `AGENTS.md`.
    Dir(PathBuf),
    /// One file that is the whole user config.
    File(PathBuf),
    /// No user config, and no project config.
    Clean,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self::Dir(crate::config_dir())
    }
}

impl UserConfig {
    /// What `--config <path>` names: a directory is a config directory,
    /// anything else a single config file. `path` is made absolute.
    pub fn from_path(path: &Path) -> Self {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if path.is_dir() {
            Self::Dir(path)
        } else {
            Self::File(path)
        }
    }

    /// The config directory, when this config has one.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Self::Dir(dir) => Some(dir),
            Self::File(_) | Self::Clean => None,
        }
    }

    /// The `early.lua` this config runs, which may not exist.
    pub fn early_lua(&self) -> Option<PathBuf> {
        self.dir().map(|dir| dir.join("early.lua"))
    }

    /// The `init.lua` this config runs, which may not exist.
    pub fn init_lua(&self) -> Option<PathBuf> {
        match self {
            Self::Dir(dir) => Some(dir.join("init.lua")),
            Self::File(file) => Some(file.clone()),
            Self::Clean => None,
        }
    }

    /// The directory `require` searches for this config's modules.
    pub fn lua_dir(&self) -> Option<PathBuf> {
        self.dir().map(|dir| dir.join("lua"))
    }

    /// The `lua/` directory of each package in `packages/`, by package name,
    /// which `require` searches after `lua_dir`.
    pub fn package_lua_dirs(&self) -> Vec<PathBuf> {
        let Some(Ok(entries)) = self
            .dir()
            .map(|dir| std::fs::read_dir(dir.join("packages")))
        else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path().join("lua"))
            .collect();
        dirs.sort();
        dirs
    }

    /// Whether a trusted project's `.smelt/` config loads with this config.
    pub fn loads_project(&self) -> bool {
        !matches!(self, Self::Clean)
    }

    /// The command-line arguments that select this config: none for the
    /// default config directory.
    pub fn args(&self) -> Vec<String> {
        match self {
            Self::Dir(dir) if *dir == crate::config_dir() => Vec::new(),
            Self::Dir(path) | Self::File(path) => {
                vec!["--config".into(), path.to_string_lossy().into_owned()]
            }
            Self::Clean => vec!["--clean".into()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    fn a_directory_path_is_a_config_directory_and_anything_else_one_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("work.lua");
        assert_eq!(
            UserConfig::from_path(tmp.path()),
            UserConfig::Dir(tmp.path().to_path_buf())
        );
        assert_eq!(UserConfig::from_path(&file), UserConfig::File(file.clone()));

        let dir = UserConfig::Dir(tmp.path().to_path_buf());
        assert_eq!(dir.init_lua(), Some(tmp.path().join("init.lua")));
        assert_eq!(dir.early_lua(), Some(tmp.path().join("early.lua")));
        let file = UserConfig::File(file.clone());
        assert_eq!(file.init_lua(), Some(tmp.path().join("work.lua")));
        assert_eq!(file.early_lua(), None);
        assert_eq!(file.lua_dir(), None);
        assert_eq!(UserConfig::Clean.init_lua(), None);
        assert!(!UserConfig::Clean.loads_project());
    }

    #[test]
    #[serial]
    fn args_select_the_same_config_again() {
        assert!(UserConfig::default().args().is_empty());
        assert_eq!(
            UserConfig::File(PathBuf::from("/w/init.lua")).args(),
            ["--config", "/w/init.lua"]
        );
        assert_eq!(
            UserConfig::Dir(PathBuf::from("/profiles/work")).args(),
            ["--config", "/profiles/work"]
        );
        assert_eq!(UserConfig::Clean.args(), ["--clean"]);
    }
}
