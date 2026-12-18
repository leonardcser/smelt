//! A workspace held in memory, so tests show that tools reach files only
//! through [`Workspace`]. It runs no processes.

use super::{
    DirEntry, EntryKind, FileRead, GlobLimits, GlobMatch, GlobSearch, Metadata, Process,
    ProcessSpec, Workspace, WriteCondition, WriteError,
};
use crate::file_rules::RootedRules;
use futures_util::future::BoxFuture;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

#[derive(Default)]
pub(crate) struct MemoryWorkspace {
    files: Mutex<BTreeMap<PathBuf, (Vec<u8>, u64)>>,
    clock: Mutex<u64>,
}

impl MemoryWorkspace {
    pub(crate) fn with_file(self, path: impl Into<PathBuf>, contents: &str) -> Self {
        let mtime = self.tick();
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), (contents.as_bytes().to_vec(), mtime));
        self
    }

    pub(crate) fn text(&self, path: &Path) -> Option<String> {
        let files = self.files.lock().unwrap();
        files
            .get(path)
            .map(|(bytes, _)| String::from_utf8_lossy(bytes).into_owned())
    }

    fn tick(&self) -> u64 {
        let mut clock = self.clock.lock().unwrap();
        *clock += 1;
        *clock
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.files
            .lock()
            .unwrap()
            .keys()
            .any(|file| file.starts_with(path) && file != path)
    }
}

fn not_found() -> io::Error {
    io::Error::from(io::ErrorKind::NotFound)
}

impl Workspace for MemoryWorkspace {
    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        if let Some((bytes, mtime_ms)) = self.files.lock().unwrap().get(path) {
            return Ok(Metadata {
                kind: EntryKind::File,
                len: bytes.len() as u64,
                mtime_ms: *mtime_ms,
                revision: *mtime_ms,
            });
        }
        if self.is_dir(path) {
            return Ok(Metadata {
                kind: EntryKind::Dir,
                len: 0,
                mtime_ms: 0,
                revision: 0,
            });
        }
        Err(not_found())
    }

    fn read(&self, path: &Path, max_bytes: Option<usize>) -> io::Result<FileRead> {
        let files = self.files.lock().unwrap();
        let (bytes, mtime_ms) = files.get(path).ok_or_else(not_found)?;
        let end = max_bytes.map_or(bytes.len(), |max| max.min(bytes.len()));
        Ok(FileRead {
            bytes: bytes[..end].to_vec(),
            len: bytes.len() as u64,
            revision: *mtime_ms,
        })
    }

    fn write(
        &self,
        path: &Path,
        contents: &[u8],
        condition: WriteCondition,
    ) -> Result<u64, WriteError> {
        let mtime = self.tick();
        let mut files = self.files.lock().unwrap();
        match (condition, files.get(path)) {
            (WriteCondition::Create, Some(_)) => return Err(WriteError::Exists),
            (WriteCondition::Unchanged(_), None) => return Err(WriteError::Missing),
            (WriteCondition::Unchanged(expected), Some((_, current))) if *current != expected => {
                return Err(WriteError::Changed)
            }
            _ => {}
        }
        files.insert(path.to_path_buf(), (contents.to_vec(), mtime));
        Ok(mtime)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let files = self.files.lock().unwrap();
        let mut entries: Vec<DirEntry> = Vec::new();
        for file in files.keys() {
            let Ok(rest) = file.strip_prefix(path) else {
                continue;
            };
            let mut components = rest.components();
            let Some(first) = components.next() else {
                continue;
            };
            let entry = DirEntry {
                path: path.join(first),
                kind: if components.next().is_some() {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn remove(&self, path: &Path, _recursive: bool) -> io::Result<()> {
        let mut files = self.files.lock().unwrap();
        files.remove(path).map(|_| ()).ok_or_else(not_found)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut files = self.files.lock().unwrap();
        let file = files.remove(from).ok_or_else(not_found)?;
        files.insert(to.to_path_buf(), file);
        Ok(())
    }

    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        let mut files = self.files.lock().unwrap();
        let file = files.get(from).cloned().ok_or_else(not_found)?;
        let len = file.0.len() as u64;
        files.insert(to.to_path_buf(), file);
        Ok(len)
    }

    fn glob(
        &self,
        pattern: &str,
        dir: &Path,
        rules: &RootedRules,
        limits: GlobLimits,
    ) -> Result<GlobSearch, String> {
        let rules = rules.starting_at(dir);
        let matcher = globset::Glob::new(pattern)
            .map_err(|error| format!("invalid glob pattern: {error}"))?
            .compile_matcher();
        let files = self.files.lock().unwrap();
        let mut search = GlobSearch {
            matches: Vec::new(),
            scanned: 0,
            match_limit_hit: false,
            scan_limit_hit: false,
            timed_out: false,
        };
        for (path, (_, mtime_ms)) in files.iter() {
            let Ok(relative) = path.strip_prefix(dir) else {
                continue;
            };
            if !rules.admits(path, false) {
                continue;
            }
            search.scanned += 1;
            if matcher.is_match(relative) {
                search.matches.push(GlobMatch {
                    mtime: UNIX_EPOCH + Duration::from_millis(*mtime_ms),
                    path: path.display().to_string(),
                });
            }
            if search.matches.len() >= limits.max {
                search.match_limit_hit = true;
                break;
            }
        }
        Ok(search)
    }

    fn spawn(&self, _spec: ProcessSpec) -> BoxFuture<'_, io::Result<Box<dyn Process>>> {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the memory workspace runs no processes",
            ))
        })
    }
}
