//! What a session hands to the process that takes over from it after
//! `smelt.restart()`: the state its saved session does not hold.
//!
//! It travels in a private file whose path the new process finds in its
//! environment. The two processes may run different smelt versions, so a new
//! field needs a default.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use smelt_tools::process::UnattendedJob;

use crate::app::TuiApp;
use crate::smelt_edit::AttachedText;
use smelt_buffer::attachment::{Attachment, ATTACHMENT_MARKER};

/// Names the handoff file for the process that takes over.
pub const PATH_ENV: &str = "SMELT_HANDOFF";

/// How long a restart waits for commands to end before their replacements
/// start.
const JOBS_END_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Handoff {
    /// The unsent prompt.
    pub(crate) draft: Option<Draft>,
    pub(crate) stash: Option<Draft>,
    /// Servers and other commands the agent left running.
    pub(crate) jobs: Vec<UnattendedJob>,
    /// `/control on` or `/control off`, over the setting.
    pub(crate) control: Option<bool>,
    /// The session goes on without its window.
    pub background: bool,
    /// The environment of the terminal that shows the session, if it is not
    /// the one the session started on.
    pub terminal_env: Option<HashMap<String, String>>,
}

/// Prompt text with its images.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Draft {
    /// Holds one attachment marker per image.
    text: String,
    images: Vec<Image>,
    pub(crate) cursor: usize,
    pub(crate) from_paste: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Image {
    label: String,
    data_url: String,
}

impl Draft {
    pub(crate) fn new(text: &AttachedText, cursor: usize, from_paste: bool) -> Self {
        Self {
            text: text.text().to_owned(),
            images: text
                .attachments()
                .iter()
                .map(|image| Image {
                    label: image.label().to_owned(),
                    data_url: image.data_url().to_owned(),
                })
                .collect(),
            cursor,
            from_paste,
        }
    }

    pub(crate) fn into_text(self) -> AttachedText {
        if self.text.matches(ATTACHMENT_MARKER).count() != self.images.len() {
            return AttachedText::plain(self.text);
        }
        let images = self
            .images
            .into_iter()
            .map(|image| Attachment::image(image.label, image.data_url))
            .collect();
        AttachedText::new(self.text, images)
    }
}

impl Handoff {
    /// Writes the handoff to a new file in `dir` that only this user can
    /// read.
    pub fn save(&self, dir: &Path) -> io::Result<PathBuf> {
        let mut file = tempfile::Builder::new()
            .prefix("smelt-handoff-")
            .suffix(".json")
            .tempfile_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        let (_, path) = file.keep()?;
        Ok(path)
    }

    /// Reads the handoff file at `path` and removes it.
    pub fn take(path: &Path) -> io::Result<Self> {
        let read = std::fs::read(path);
        let _ = std::fs::remove_file(path);
        Ok(serde_json::from_slice(&read?)?)
    }
}

impl TuiApp {
    /// Collects what the process that takes over needs, and ends the running
    /// commands so it can start its own.
    pub(crate) async fn hand_off(&mut self) -> Handoff {
        let context = crate::input::prompt_ctx_ref(&self.ui);
        let handoff = Handoff {
            draft: self.prompt.unsent(context),
            stash: self.prompt.stashed(),
            jobs: self.core.jobs.unattended(),
            control: self.control_override,
            background: self.windows.background(),
            terminal_env: smelt_term::env::attached().map(|vars| {
                vars.into_iter()
                    .filter_map(|(name, value)| {
                        Some((name.into_string().ok()?, value.into_string().ok()?))
                    })
                    .collect()
            }),
        };
        let _ = tokio::time::timeout(JOBS_END_TIMEOUT, self.core.jobs.clear_and_wait()).await;
        handoff
    }

    /// Continues from what the previous process of this session handed over.
    pub(crate) async fn take_over(&mut self, handoff: Handoff) {
        let mut context = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt
            .take_over(&mut context, handoff.draft, handoff.stash);
        let _ = self.queue_prompt_text_changed_if_dirty();
        self.control_override = handoff.control;
        self.sync_control();

        let shell = self.core.shell_spec();
        let mut restarted = Vec::new();
        let mut failed = Vec::new();
        for job in handoff.jobs {
            let command = job.command.lines().next().unwrap_or_default().to_owned();
            let now = self.core.clock.instant_now();
            match self.core.jobs.run_again(job, &shell, now).await {
                Ok(()) => restarted.push(command),
                Err(error) => failed.push(format!("{command}: {error}")),
            }
        }
        if !failed.is_empty() {
            self.notify_error(format!("could not run again: {}", failed.join(", ")));
        } else if !restarted.is_empty() {
            self.notify(format!("running again: {}", restarted.join(", ")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handoff_file_is_private_and_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let text = AttachedText::new(
            format!("look at {ATTACHMENT_MARKER} é"),
            vec![Attachment::image(
                "shot.png".into(),
                "data:image/png;base64,AA==".into(),
            )],
        );
        let handoff = Handoff {
            draft: Some(Draft::new(&text, 4, true)),
            stash: None,
            jobs: vec![UnattendedJob {
                id: "proc_3".into(),
                command: "npm run dev".into(),
                description: None,
                cwd: "/work".into(),
                sandbox: None,
                output_path: None,
            }],
            control: Some(true),
            background: true,
            terminal_env: Some([("TERM".into(), "xterm".into())].into()),
        };
        let path = handoff.save(dir.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let taken = Handoff::take(&path).unwrap();
        assert_eq!(taken, handoff);
        let restored = taken.draft.unwrap().into_text();
        assert_eq!(restored.text(), text.text());
        assert_eq!(restored.attachments()[0].label(), "shot.png");
        assert!(!path.exists());
    }
}
