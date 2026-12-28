//! Installation-scoped snapshots. The OS lock, not a timestamp or PID, proves liveness.

use super::{program, Build, Channel, Report};
use serde::{Deserialize, Serialize};
use smelt_upgrade::Step;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STATUS_FILE: &str = ".smelt-upgrade.status.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    Checking,
    Available,
    Downloading,
    Installing,
    Installed,
    UpToDate,
    Failed,
    Interrupted,
}

impl Stage {
    fn terminal(self) -> bool {
        matches!(
            self,
            Self::Available | Self::Installed | Self::UpToDate | Self::Failed | Self::Interrupted
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Status {
    /// Ends in the process ID of the installer.
    pub operation_id: String,
    pub channel: Option<Channel>,
    pub target: Option<String>,
    pub executable: PathBuf,
    pub stage: Stage,
    pub running: bool,
    /// Unix milliseconds.
    pub started_at_ms: u64,
    /// Unix milliseconds.
    pub updated_at_ms: u64,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error: Option<String>,
    #[serde(skip)]
    write_warning: bool,
}

/// What every command prints as JSON. An unknown target stays unknown.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Snapshot {
    /// Identity of the binary that answers, as `--version` prints it.
    pub current: String,
    /// The place of `current` in `main`, to compare builds. Only published
    /// builds have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_order: Option<u32>,
    /// The last installation, or the one that runs. A check does not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// What this command found, unless it only follows an installation.
    #[serde(flatten)]
    pub report: Option<Report>,
}

impl Snapshot {
    pub fn of(build: &Build, status: Option<Status>, report: Option<Report>) -> Self {
        Self {
            current: build.display.clone(),
            current_order: build.order,
            status,
            report,
        }
    }

    pub fn read(exe: &Path, build: &Build) -> Result<Self, String> {
        let mut status = read(exe)?;
        if let Some(status) = &mut status {
            // A crash or failed telemetry write after the swap must not hide a
            // successfully installed binary. This CLI executes the image on disk.
            if status.stage == Stage::Interrupted && status.target.as_ref() == Some(&build.display)
            {
                status.stage = Stage::Installed;
            }
        }
        Ok(Self::of(build, status, None))
    }

    pub fn text(&self) -> String {
        self.status.as_ref().map_or_else(
            || "no upgrade has been recorded for this installation".to_string(),
            Status::text,
        )
    }
}

impl Status {
    pub fn new(exe: &Path, channel: Option<Channel>, stage: Stage) -> Self {
        let now = now_ms();
        Self {
            operation_id: format!(
                "{}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                std::process::id()
            ),
            channel,
            target: None,
            executable: exe.to_path_buf(),
            stage,
            running: true,
            started_at_ms: now,
            updated_at_ms: now,
            downloaded_bytes: 0,
            total_bytes: None,
            error: None,
            write_warning: false,
        }
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.updated_at_ms = now_ms();
        self.running = !self.stage.terminal();
        let path = path(&self.executable)?;
        let data = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        smelt_paths::write_atomic(&path, &data)
            .map_err(|e| format!("write upgrade status {}: {e}", path.display()))
    }

    pub fn publish(&mut self) {
        if let Err(error) = self.save() {
            if !self.write_warning {
                super::say_err(format_args!(
                    "warning: upgrade progress unavailable: {error}"
                ));
                self.write_warning = true;
            }
        }
    }

    pub fn stage(&mut self, stage: Stage) {
        self.stage = stage;
        self.publish();
    }

    pub fn step(&mut self, step: Step) {
        if let Step::Downloading { bytes, total } = step {
            self.downloaded_bytes = bytes;
            self.total_bytes = total;
        }
        self.stage(match step {
            Step::Downloading { .. } => Stage::Downloading,
            Step::Installing => Stage::Installing,
        });
    }

    pub fn text(&self) -> String {
        let target = self.target.as_deref().unwrap_or("smelt");
        let channel = match self.channel {
            Some(Channel::Stable) => "stable",
            Some(Channel::Unstable) => "unstable",
            None => "unknown channel",
        };
        let mut text = format!(
            "{target} ({channel}): {}",
            match self.stage {
                Stage::Checking => "checking for updates",
                Stage::Available => "update available; run /upgrade to install",
                Stage::Downloading => "downloading",
                Stage::Installing => "installing",
                Stage::Installed => "installed, restart smelt to use it",
                Stage::UpToDate => "up to date",
                Stage::Failed => "failed",
                Stage::Interrupted => "interrupted; run /upgrade to retry",
            }
        );
        if self.stage == Stage::Downloading {
            match self.total_bytes.filter(|total| *total > 0) {
                Some(total) => text.push_str(&format!(
                    " ({}/{} bytes, {}%)",
                    self.downloaded_bytes,
                    total,
                    self.downloaded_bytes.saturating_mul(100) / total
                )),
                None => text.push_str(&format!(" ({} bytes)", self.downloaded_bytes)),
            }
        }
        if let Some(error) = &self.error {
            text.push_str(&format!(": {error}"));
        }
        text
    }
}

fn now_ms() -> u64 {
    protocol::clock::unix_ms(SystemTime::now())
}

fn path(exe: &Path) -> Result<PathBuf, String> {
    exe.parent()
        .map(|dir| dir.join(STATUS_FILE))
        .ok_or_else(|| format!("{} has no parent directory", exe.display()))
}

/// Read-only and offline, including for installations the reader cannot modify.
pub(super) fn read(exe: &Path) -> Result<Option<Status>, String> {
    let path = path(exe)?;
    let lock_path = program(exe).lock_path()?;
    let lock = match fs::File::open(&lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read upgrade lock: {e}")),
    };
    // Hold a successful shared probe through the read, so a new writer cannot
    // publish between the liveness check and the snapshot and appear interrupted.
    let active = match lock.try_lock_shared() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(e)) => return Err(format!("inspect upgrade lock: {e}")),
    };
    // A snapshot this version cannot parse, such as one an older smelt wrote,
    // counts as none: it is progress telemetry, not state to recover.
    let mut status: Option<Status> = match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("read upgrade status: {e}")),
    };
    if active && status.is_none() {
        // An older installer may hold the lock without publishing snapshots.
        status = Some(Status::new(exe, None, Stage::Checking));
    }
    if let Some(status) = &mut status {
        status.running = active && !status.stage.terminal();
        if !active && !status.stage.terminal() {
            status.stage = Stage::Interrupted;
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_proves_liveness_even_when_snapshot_is_old() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("smelt");
        assert!(read(&exe).unwrap().is_none());
        let lock = program(&exe).try_lock().unwrap().unwrap();
        let mut status = Status::new(&exe, Some(Channel::Stable), Stage::Downloading);
        status.started_at_ms = 1;
        status.target = Some("v0.7.0".into());
        status.downloaded_bytes = 512;
        status.total_bytes = Some(1024);
        status.save().unwrap();
        let running = read(&exe).unwrap().unwrap();
        assert!(running.running);
        assert_eq!(running.operation_id, status.operation_id);
        assert!(running.text().contains("50%"));
        drop(lock);
        let interrupted = read(&exe).unwrap().unwrap();
        assert!(!interrupted.running);
        assert_eq!(interrupted.stage, Stage::Interrupted);
        assert!(program(&exe).try_lock().unwrap().is_some());
    }

    #[test]
    fn disk_identity_recovers_completion_after_missing_final_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("smelt");
        let lock = program(&exe).try_lock().unwrap().unwrap();
        let mut status = Status::new(&exe, Some(Channel::Stable), Stage::Installing);
        status.target = Some("v0.7.0".into());
        status.save().unwrap();
        drop(lock);
        let read = |display: &str| {
            let build = Build {
                display: display.into(),
                ..Build::current()
            };
            Snapshot::read(&exe, &build).unwrap().status.unwrap()
        };
        let unchanged = read("v0.6.0");
        assert_eq!(unchanged.stage, Stage::Interrupted);
        let installed = read("v0.7.0");
        assert_eq!(installed.stage, Stage::Installed);
        assert!(!installed.running);
    }

    #[test]
    fn terminal_results_survive_unlock_without_becoming_interrupted() {
        for stage in [
            Stage::Available,
            Stage::Installed,
            Stage::UpToDate,
            Stage::Failed,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("smelt");
            let lock = program(&exe).try_lock().unwrap().unwrap();
            let mut status = Status::new(&exe, Some(Channel::Unstable), stage);
            status.save().unwrap();
            assert_eq!(read(&exe).unwrap().unwrap().stage, stage);
            drop(lock);
            let result = read(&exe).unwrap().unwrap();
            assert_eq!(result.stage, stage);
            assert!(!result.running);
        }
    }

    #[test]
    fn unreadable_snapshot_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("smelt");
        let lock = program(&exe).try_lock().unwrap().unwrap();
        drop(lock);
        fs::write(path(&exe).unwrap(), br#"{"started_at": 1}"#).unwrap();
        assert!(read(&exe).unwrap().is_none());
    }

    #[test]
    fn lock_without_snapshot_is_reported_as_checking() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("smelt");
        let lock = program(&exe).try_lock().unwrap().unwrap();
        let status = read(&exe).unwrap().unwrap();
        assert!(status.running);
        assert_eq!(status.stage, Stage::Checking);
        assert!(status.channel.is_none());
        drop(lock);
        assert!(read(&exe).unwrap().is_none());
    }
}
