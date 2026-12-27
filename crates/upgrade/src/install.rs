//! Downloads an archive, checks it and swaps the program in it into place.

use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Staging directories older than this belong to an interrupted upgrade.
const STALE_STAGING_AGE: Duration = Duration::from_secs(60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const SELF_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// The time between two reports of how far a download is.
const DOWNLOAD_REPORT: Duration = Duration::from_millis(250);

/// A program and where it is installed.
#[derive(Clone, Debug)]
pub struct Program {
    /// Of its executable and in the names of its archives.
    pub name: &'static str,
    pub exe: PathBuf,
}

/// A published build.
#[derive(Clone, Debug)]
pub struct Archive {
    /// The address of its directory, which has the `SHA256SUMS` too.
    pub release: String,
    pub file: String,
    pub identity: Identity,
}

impl Archive {
    fn address(&self) -> String {
        format!("{}/{}", self.release, self.file)
    }
}

/// What the build has to answer to `--version`, after its name.
#[derive(Clone, Debug)]
pub enum Identity {
    Version(String),
    /// Anything that ends in the abbreviated commit.
    Commit(String),
}

impl Identity {
    fn matches(&self, version: &str) -> bool {
        match self {
            Self::Version(expected) => version == expected,
            Self::Commit(commit) => {
                let short = version.rsplit('-').next().unwrap_or(version);
                short.len() >= 7 && commit.starts_with(short)
            }
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Version(name) | Self::Commit(name) => name,
        }
    }
}

/// What an installation does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Downloading { bytes: u64, total: Option<u64> },
    Verifying,
    Extracting,
    Validating,
    Installing,
}

impl Program {
    /// Locked while an upgrade runs. Programs in one directory have their own.
    pub fn lock_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .directory()?
            .join(format!(".{}-upgrade.lock", self.name)))
    }

    /// The right to install, or nothing while another process has it.
    pub fn try_lock(&self) -> Result<Option<Lock>, String> {
        let path = self.lock_path()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| self.cannot_write(&e))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock { file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(format!("lock upgrade {}: {e}", path.display())),
        }
    }

    /// Whether this build was the last one to fail here, so that it is likely to
    /// do so again. A lost connection says nothing about the build.
    pub fn has_failed(&self, archive: &Archive) -> bool {
        let failed = self.failure_path().and_then(|path| fs::read(path).ok());
        failed.is_some_and(|failed| failed == archive.address().as_bytes())
    }

    /// Puts the program of `archive` in the place of this one, and returns what
    /// it calls its version. `_lock` proves that no other process does the same.
    pub async fn install(
        &self,
        _lock: &Lock,
        archive: &Archive,
        report: &mut dyn FnMut(Step),
    ) -> Result<String, String> {
        let mut has_build = false;
        let installed = self
            .try_install(archive, &mut |step| {
                has_build |= !matches!(step, Step::Downloading { .. });
                report(step);
            })
            .await;
        if let Some(path) = self.failure_path() {
            // At worst it tries once more.
            let _ = match &installed {
                Ok(_) => fs::remove_file(path),
                Err(_) if has_build => fs::write(path, archive.address()),
                Err(_) => Ok(()),
            };
        }
        installed
    }

    async fn try_install(
        &self,
        archive: &Archive,
        report: &mut dyn FnMut(Step),
    ) -> Result<String, String> {
        // Staging next to the executable keeps the final rename on one
        // filesystem, and fails before any download when the directory is not
        // writable.
        let staging = Staging::create(self)?;
        let Archive { release, file, .. } = archive;
        report(Step::Downloading {
            bytes: 0,
            total: None,
        });
        let sums = download(&format!("{release}/SHA256SUMS")).await?;
        let expected = checksum_for(&String::from_utf8_lossy(&sums), file)
            .ok_or_else(|| format!("SHA256SUMS has no entry for {file}"))?;
        let data = download_reporting(&archive.address(), DOWNLOAD_TIMEOUT, &mut |bytes, total| {
            report(Step::Downloading { bytes, total })
        })
        .await?;
        report(Step::Verifying);
        verify_checksum(&data, &expected).map_err(|actual| {
            format!("{file} checksum mismatch: expected {expected}, got {actual}")
        })?;
        report(Step::Extracting);
        let candidate = staging.unpack(self.name, &data)?;
        report(Step::Validating);
        let version = self.check_itself(&candidate, &archive.identity).await?;
        report(Step::Installing);
        staging.install(&self.exe, &candidate)?;
        Ok(version)
    }

    /// Run the candidate once so a binary that cannot start on this machine, or
    /// reports another version, never replaces a working one.
    async fn check_itself(&self, candidate: &Path, identity: &Identity) -> Result<String, String> {
        validate_candidate(candidate)?;
        let name = self.name;
        let output = tokio::time::timeout(
            SELF_CHECK_TIMEOUT,
            tokio::process::Command::new(candidate)
                .arg("--version")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| format!("{name} candidate did not answer `--version`"))?
        .map_err(|e| format!("{name} candidate does not run on this machine: {e}"))?;
        let printed = String::from_utf8_lossy(&output.stdout);
        let version = printed.trim().strip_prefix(name).map(str::trim);
        match version.filter(|version| output.status.success() && identity.matches(version)) {
            Some(version) => Ok(version.to_owned()),
            None => Err(format!(
                "{name} candidate failed its self-check: expected {}, got `{}` ({})",
                identity.name(),
                printed.trim(),
                output.status
            )),
        }
    }

    /// Remove staging directories left by interrupted upgrades, and on Windows
    /// the replaced executables of finished ones.
    pub fn remove_stale_staging(&self) {
        self.remove_staging_older_than(STALE_STAGING_AGE);
    }

    fn remove_staging_older_than(&self, max_age: Duration) {
        let Some(entries) = self.directory().ok().and_then(|dir| fs::read_dir(dir).ok()) else {
            return;
        };
        // Install directories like `/usr/bin` are large: match names before
        // touching metadata.
        let prefix = self.staging_prefix();
        let staging = entries.flatten().filter(|entry| {
            let name = entry.file_name();
            name.to_str().is_some_and(|name| name.starts_with(&prefix))
        });
        for entry in staging {
            let path = entry.path();
            let is_stale = entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age >= max_age));
            if is_stale {
                let _ = fs::remove_dir_all(path);
            }
        }
    }

    /// Ends in the process that made it, unlike the lock beside it.
    fn staging_prefix(&self) -> String {
        format!(".{}-upgrade-", self.name)
    }

    /// Names the build that failed last.
    fn failure_path(&self) -> Option<PathBuf> {
        let directory = self.directory().ok()?;
        Some(directory.join(format!(".{}-upgrade.failed", self.name)))
    }

    fn directory(&self) -> Result<&Path, String> {
        self.exe
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", self.exe.display()))
    }

    fn cannot_write(&self, error: &std::io::Error) -> String {
        let directory = self.directory().unwrap_or(&self.exe).display();
        format!(
            "cannot write to {directory}, where {} is installed: {error}",
            self.name
        )
    }
}

/// Held while an upgrade installs. Released when dropped, or by the OS when
/// the process dies.
#[derive(Debug)]
pub struct Lock {
    file: fs::File,
}

impl Drop for Lock {
    fn drop(&mut self) {
        // A concurrent fork can briefly inherit this descriptor before exec.
        // Releasing ownership must not wait for that unrelated child to exec.
        let _ = self.file.unlock();
    }
}

/// A small file.
pub(crate) async fn download(url: &str) -> Result<Vec<u8>, String> {
    download_reporting(url, REQUEST_TIMEOUT, &mut |_, _| {}).await
}

/// Tells `report` how many bytes it has and how many there are.
async fn download_reporting(
    url: &str,
    timeout: Duration,
    report: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let mut response = CLIENT
        .get_or_init(smelt_http::client)
        .get(url)
        .header("user-agent", "smelt-upgrade")
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("download failed: {e}"))?;
    let total = response.content_length();
    report(0, total);
    let mut bytes = Vec::new();
    let mut reported = Instant::now();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("download failed: {e}"))?
    {
        bytes.extend_from_slice(&chunk);
        if reported.elapsed() >= DOWNLOAD_REPORT {
            report(bytes.len() as u64, total);
            reported = Instant::now();
        }
    }
    report(bytes.len() as u64, total);
    Ok(bytes)
}

/// Checksum listed for `file` in `sha256sum` output.
fn checksum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim_start();
        let name = name.strip_prefix('*').unwrap_or(name);
        (name == file).then(|| hash.to_ascii_lowercase())
    })
}

/// `Err` carries the actual checksum.
fn verify_checksum(data: &[u8], expected: &str) -> Result<(), String> {
    let actual = Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if actual == expected {
        Ok(())
    } else {
        Err(actual)
    }
}

/// Private directory next to the executable. Removed on drop unless it must
/// outlive the process (Windows keeps the replaced executable there).
struct Staging {
    root: PathBuf,
    keep: bool,
}

impl Staging {
    fn create(program: &Program) -> Result<Self, String> {
        let parent = program.directory()?;
        let prefix = program.staging_prefix();
        for attempt in 0..100u32 {
            let root = parent.join(format!("{prefix}{}-{attempt}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => return Ok(Self { root, keep: false }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(program.cannot_write(&error));
                }
                Err(error) => {
                    return Err(format!(
                        "create upgrade staging directory {}: {error}",
                        root.display()
                    ));
                }
            }
        }
        Err("could not allocate a unique upgrade staging directory".to_string())
    }

    /// Extract the executable from an archive.
    fn unpack(&self, name: &str, archive: &[u8]) -> Result<PathBuf, String> {
        let archive_path = self.root.join("release.tar.gz");
        fs::write(&archive_path, archive).map_err(|e| format!("write release archive: {e}"))?;
        let executable = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let output = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&self.root)
            .arg(&executable)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("extract release archive: cannot run tar: {e}"))?;
        if !output.status.success() {
            let printed = String::from_utf8_lossy(&output.stderr);
            let cause = printed.lines().next().unwrap_or("tar failed");
            return Err(format!("extract release archive: {cause}"));
        }
        Ok(self.root.join(executable))
    }

    fn install(mut self, exe: &Path, candidate: &Path) -> Result<(), String> {
        let backup = self
            .root
            .join(format!("previous{}", std::env::consts::EXE_SUFFIX));
        match replace_executable(exe, candidate, &backup, |from, to| fs::rename(from, to)) {
            Ok(keep) => {
                self.keep = keep;
                Ok(())
            }
            Err(error) => {
                self.keep = error.rollback_failed;
                Err(error.message)
            }
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn validate_candidate(candidate: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(candidate)
        .map_err(|error| format!("candidate is missing: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "candidate is not a regular file: {}",
            candidate.display()
        ));
    }
    if metadata.len() == 0 {
        return Err("candidate is empty".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err("candidate is not executable".to_string());
        }
    }
    Ok(())
}

#[derive(Debug)]
struct ReplaceExecutableError {
    message: String,
    rollback_failed: bool,
}

/// Swap `candidate` in at `executable`. Returns whether `backup` must outlive
/// this process.
fn replace_executable(
    executable: &Path,
    candidate: &Path,
    backup: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<bool, ReplaceExecutableError> {
    #[cfg(unix)]
    {
        fs::hard_link(executable, backup).map_err(|error| ReplaceExecutableError {
            message: format!(
                "back up current executable {} to {}: {error}",
                executable.display(),
                backup.display()
            ),
            rollback_failed: false,
        })?;

        if let Err(install_error) = rename(candidate, executable) {
            return match fs::remove_file(backup) {
                Ok(()) => Err(ReplaceExecutableError {
                    message: format!(
                        "install replacement executable {}: {install_error}; current executable was not changed",
                        executable.display()
                    ),
                    rollback_failed: false,
                }),
                Err(cleanup_error) => Err(ReplaceExecutableError {
                    message: format!(
                        "install replacement executable {}: {install_error}; current executable was not changed; cleanup failed and its backup remains at {}: {cleanup_error}",
                        executable.display(),
                        backup.display()
                    ),
                    rollback_failed: true,
                }),
            };
        }
        fs::remove_file(backup).map_err(|error| ReplaceExecutableError {
            message: format!(
                "replacement installed but removing previous executable {} failed: {error}",
                backup.display()
            ),
            rollback_failed: true,
        })?;
        Ok(false)
    }

    #[cfg(not(unix))]
    {
        rename(executable, backup).map_err(|error| ReplaceExecutableError {
            message: format!(
                "move current executable {} to staging: {error}",
                executable.display()
            ),
            rollback_failed: false,
        })?;

        if let Err(install_error) = rename(candidate, executable) {
            return match rename(backup, executable) {
                Ok(()) => Err(ReplaceExecutableError {
                    message: format!(
                        "install replacement executable {}: {install_error}; restored previous executable",
                        executable.display()
                    ),
                    rollback_failed: false,
                }),
                Err(rollback_error) => Err(ReplaceExecutableError {
                    message: format!(
                        "install replacement executable {}: {install_error}; rollback failed: {rollback_error}; previous executable remains at {}",
                        executable.display(),
                        backup.display()
                    ),
                    rollback_failed: true,
                }),
            };
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_by_exact_file_name() {
        let sums = "AAAA  smelt-aarch64-apple-darwin.tar.gz\n\
                    bbbb *smelt-x86_64-unknown-linux-musl.tar.gz\n";
        assert_eq!(
            checksum_for(sums, "smelt-aarch64-apple-darwin.tar.gz").as_deref(),
            Some("aaaa")
        );
        assert_eq!(
            checksum_for(sums, "smelt-x86_64-unknown-linux-musl.tar.gz").as_deref(),
            Some("bbbb")
        );
        assert_eq!(checksum_for(sums, "smelt-x86_64-apple-darwin.tar.gz"), None);
        assert_eq!(checksum_for(sums, "apple-darwin.tar.gz"), None);

        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(verify_checksum(b"hello", digest), Ok(()));
        assert_eq!(verify_checksum(b"hellO", digest).unwrap_err().len(), 64);
    }

    #[test]
    fn a_build_of_a_commit_names_it_at_the_end_of_its_version() {
        let commit = Identity::Commit("ca1253964".repeat(5));
        for version in ["v0.6.3-12-ca12539", "v0.0.0-dev-ca1253964", "ca1253964"] {
            assert!(commit.matches(version), "{version}");
        }
        for version in ["v0.6.3-12-ca12530", "v0.6.3-12-ca12539-dirty", "v0.6.3", ""] {
            assert!(!commit.matches(version), "{version}");
        }
    }

    fn program(directory: &Path) -> Program {
        Program {
            name: "smelt",
            exe: directory.join("smelt"),
        }
    }

    #[test]
    fn one_process_at_a_time_installs_a_program() {
        let dir = tempfile::tempdir().unwrap();
        let program = program(dir.path());
        let other = Program {
            name: "smelt-mux",
            exe: dir.path().join("smelt-mux"),
        };
        let first = program.try_lock().unwrap().unwrap();
        assert!(program.try_lock().unwrap().is_none());
        assert!(other.try_lock().unwrap().is_some());
        drop(first);
        assert!(program.try_lock().unwrap().is_some());
    }

    #[test]
    fn only_old_staging_directories_of_the_program_are_stale() {
        let dir = tempfile::tempdir().unwrap();
        let [stale, other, unrelated] = [".smelt-upgrade-1-0", ".smelt-mux-upgrade-1-0", "keep-me"]
            .map(|name| dir.path().join(name));
        for path in [&stale, &other, &unrelated] {
            fs::create_dir(path).unwrap();
        }
        program(dir.path()).remove_stale_staging();
        assert!(stale.exists(), "it is fresh");
        program(dir.path()).remove_staging_older_than(Duration::ZERO);
        assert!(!stale.exists());
        assert!(other.exists() && unrelated.exists());
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn executable(path: &Path, contents: &str) {
            fs::write(path, contents).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        #[test]
        fn replacement_is_atomic_and_removes_the_previous_binary() {
            let dir = tempfile::tempdir().unwrap();
            let current = dir.path().join("current-smelt");
            let candidate = dir.path().join("candidate-smelt");
            let backup = dir.path().join("previous-smelt");
            executable(&current, "old");
            executable(&candidate, "new");

            replace_executable(&current, &candidate, &backup, |from, to| {
                assert_eq!(fs::read_to_string(&current).unwrap(), "old");
                assert_eq!(fs::read_to_string(&backup).unwrap(), "old");
                assert_eq!(from, candidate);
                assert_eq!(to, current);
                fs::rename(from, to)
            })
            .unwrap();

            assert_eq!(fs::read_to_string(&current).unwrap(), "new");
            assert!(!candidate.exists());
            assert!(!backup.exists());
        }

        #[test]
        fn failed_install_keeps_the_previous_binary_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let current = dir.path().join("current-smelt");
            let candidate = dir.path().join("candidate-smelt");
            let backup = dir.path().join("previous-smelt");
            executable(&current, "old");
            executable(&candidate, "new");
            let mut calls = 0;

            let error = replace_executable(&current, &candidate, &backup, |_, _| {
                calls += 1;
                Err(std::io::Error::other("injected install failure"))
            })
            .unwrap_err();

            assert_eq!(calls, 1);
            assert!(!error.rollback_failed);
            assert!(error.message.contains("current executable was not changed"));
            assert_eq!(fs::read_to_string(&current).unwrap(), "old");
            assert_eq!(fs::read_to_string(&candidate).unwrap(), "new");
            assert!(!backup.exists());
        }

        #[test]
        fn backup_creation_failure_does_not_touch_either_executable() {
            let dir = tempfile::tempdir().unwrap();
            let current = dir.path().join("current-smelt");
            let candidate = dir.path().join("candidate-smelt");
            let backup = dir.path().join("previous-smelt");
            executable(&current, "old");
            executable(&candidate, "new");
            executable(&backup, "occupied");
            let mut rename_called = false;

            let error = replace_executable(&current, &candidate, &backup, |_, _| {
                rename_called = true;
                Ok(())
            })
            .unwrap_err();

            assert!(!rename_called);
            assert!(!error.rollback_failed);
            assert!(error.message.contains("back up current executable"));
            assert_eq!(fs::read_to_string(&current).unwrap(), "old");
            assert_eq!(fs::read_to_string(&candidate).unwrap(), "new");
            assert_eq!(fs::read_to_string(&backup).unwrap(), "occupied");
        }

        #[test]
        fn candidate_validation_rejects_empty_non_executable_and_symlink_entries() {
            use std::os::unix::fs::symlink;

            let dir = tempfile::tempdir().unwrap();
            let candidate = dir.path().join("smelt");
            fs::write(&candidate, []).unwrap();
            assert!(validate_candidate(&candidate).is_err());

            fs::write(&candidate, b"binary").unwrap();
            fs::set_permissions(&candidate, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(validate_candidate(&candidate).is_err());

            fs::remove_file(&candidate).unwrap();
            let target = dir.path().join("target");
            executable(&target, "binary");
            symlink(&target, &candidate).unwrap();
            assert!(validate_candidate(&candidate).is_err());
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn replacement_defers_running_binary_cleanup_until_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("current-smelt.exe");
        let candidate = dir.path().join("candidate-smelt.exe");
        let backup = dir.path().join("previous-smelt.exe");
        fs::write(&current, b"old").unwrap();
        fs::write(&candidate, b"new").unwrap();

        let keep = replace_executable(&current, &candidate, &backup, |from, to| {
            fs::rename(from, to)
        })
        .unwrap();

        assert!(keep);
        assert_eq!(fs::read(&current).unwrap(), b"new");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
    }
}
