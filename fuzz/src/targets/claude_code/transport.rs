use engine::{AgentLauncher, AgentPipes};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};
use tokio::sync::mpsc;

const PIPE_BYTES: usize = 1 << 22;

/// A process the engine launched, before the harness picks it up.
pub(super) struct Launched {
    pub(super) args: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) lines: mpsc::UnboundedReceiver<String>,
    pub(super) reader: tokio::task::JoinHandle<()>,
    pub(super) stdout: DuplexStream,
}

#[derive(Default)]
pub(super) struct Launcher {
    launched: Mutex<Vec<Launched>>,
}

impl Launcher {
    pub(super) fn drain(&self) -> Vec<Launched> {
        std::mem::take(&mut *self.launched.lock().unwrap())
    }
}

impl AgentLauncher for Launcher {
    fn launch(&self, command: &tokio::process::Command) -> std::io::Result<AgentPipes> {
        let command = command.as_std();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let cwd = command
            .get_current_dir()
            .map(Path::to_owned)
            .unwrap_or_default();
        let (stdin, peer_stdin) = tokio::io::duplex(PIPE_BYTES);
        let (stdout, peer_stdout) = tokio::io::duplex(PIPE_BYTES);
        let (tx, lines) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(peer_stdin).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        self.launched.lock().unwrap().push(Launched {
            args,
            cwd,
            lines,
            reader,
            stdout: peer_stdout,
        });
        Ok(AgentPipes {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
        })
    }
}
