//! A JSON object on disk that several smelt processes write. The file is the
//! only copy, so a read sees what any of them last committed. Writes change one
//! key at a time under a lock and replace the file atomically.

use serde_json::{Map, Value};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) struct JsonStore {
    path: PathBuf,
}

impl JsonStore {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The directory of the file, which now exists, and the file's name in it.
    /// Watch these for changes: every write replaces the file.
    pub(crate) fn location(&self) -> io::Result<(&Path, &OsStr)> {
        let (Some(dir), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(io::Error::from(io::ErrorKind::InvalidFilename));
        };
        std::fs::create_dir_all(dir).map_err(|error| path_error("create directory", dir, error))?;
        Ok((dir, name))
    }

    pub(crate) fn read(&self) -> io::Result<Map<String, Value>> {
        Ok(self.parse()?.unwrap_or_default())
    }

    pub(crate) fn set(&self, key: &str, value: Value) -> io::Result<()> {
        self.write(key, Some(value), |_| true).map(drop)
    }

    /// Set `key` to `value`, or remove it, if it still encodes as `expected`.
    /// Returns false when another writer changed it.
    pub(crate) fn replace(
        &self,
        key: &str,
        expected: Option<&str>,
        value: Option<Value>,
    ) -> io::Result<bool> {
        self.write(key, value, |current| {
            current.map(Value::to_string).as_deref() == expected
        })
    }

    /// Commit `value` if `check` accepts the current one, and return whether
    /// it did. A file that is not a JSON object is kept as `<name>.json.corrupt`.
    fn write(
        &self,
        key: &str,
        value: Option<Value>,
        check: impl FnOnce(Option<&Value>) -> bool,
    ) -> io::Result<bool> {
        let _lock = self.lock()?;
        let mut data = match self.parse()? {
            Some(data) => data,
            None => {
                std::fs::rename(&self.path, self.path.with_extension("json.corrupt"))
                    .map_err(|error| path_error("set aside", &self.path, error))?;
                Map::new()
            }
        };
        if !check(data.get(key)) {
            return Ok(false);
        }
        if data.get(key) == value.as_ref() {
            return Ok(true);
        }
        match value {
            Some(value) => data.insert(key.to_owned(), value),
            None => data.shift_remove(key),
        };
        smelt_tools::fs::write_atomic(&self.path, &serde_json::to_vec(&data)?)
            .map_err(|error| path_error("write", &self.path, error))?;
        Ok(true)
    }

    /// The stored object, or `None` when the file holds something else.
    fn parse(&self) -> io::Result<Option<Map<String, Value>>> {
        match std::fs::read(&self.path) {
            Ok(raw) => Ok(serde_json::from_slice(&raw).ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(Map::new())),
            Err(error) => Err(path_error("read", &self.path, error)),
        }
    }

    /// Lock a stable sibling, since every write replaces the file itself.
    /// Dropping the handle releases the lock.
    fn lock(&self) -> io::Result<std::fs::File> {
        let path = self.path.with_extension("lock");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| path_error("create directory", parent, error))?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| path_error("open lock", &path, error))?;
        file.lock()
            .map_err(|error| path_error("lock", &path, error))?;
        Ok(file)
    }
}

fn path_error(action: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{action} {}: {error}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn concurrent_writers_lose_no_update() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let store = JsonStore::new(dir.path().join("shared.json"));
                scope.spawn(move || {
                    store.set(&format!("own-{writer}"), json!(writer)).unwrap();
                    for _ in 0..5 {
                        loop {
                            let current = store.read().unwrap().get("count").cloned();
                            let next = current.as_ref().and_then(Value::as_u64).unwrap_or(0) + 1;
                            let expected = current.map(|value| value.to_string());
                            if store
                                .replace("count", expected.as_deref(), Some(json!(next)))
                                .unwrap()
                            {
                                break;
                            }
                        }
                    }
                });
            }
        });
        let data = JsonStore::new(dir.path().join("shared.json"))
            .read()
            .unwrap();
        assert_eq!(data["count"], 40);
        for writer in 0..8 {
            assert_eq!(data[&format!("own-{writer}")], writer);
        }
    }

    #[test]
    fn unreadable_json_is_kept_beside_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, "{oops").unwrap();
        let store = JsonStore::new(&path);

        assert!(store.read().unwrap().is_empty());
        store.set("key", json!(1)).unwrap();

        assert_eq!(store.read().unwrap()["key"], 1);
        assert_eq!(
            std::fs::read_to_string(path.with_extension("json.corrupt")).unwrap(),
            "{oops"
        );
    }
}
