use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenResult {
    Opened,
    Unavailable(&'static str),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenStatus {
    can_open: bool,
    reason: Option<&'static str>,
}

impl OpenStatus {
    pub fn can_open(&self) -> bool {
        self.can_open
    }

    pub fn reason(&self) -> Option<&'static str> {
        self.reason
    }

    #[cfg(test)]
    pub(crate) fn new(can_open: bool, reason: Option<&'static str>) -> Self {
        Self { can_open, reason }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenPlatform {
    Macos,
    Linux,
    Windows,
    Other,
}

impl OpenPlatform {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenCommand {
    program: &'static str,
    args: Vec<String>,
}

pub fn open_status() -> OpenStatus {
    open_status_for(OpenPlatform::current(), |name| {
        smelt_term::env::var_os(name)
    })
}

fn open_status_for<F>(platform: OpenPlatform, env: F) -> OpenStatus
where
    F: Fn(&str) -> Option<OsString>,
{
    let has = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    let has_graphical_display = has("DISPLAY") || has("WAYLAND_DISPLAY");
    let is_ssh = has("SSH_CONNECTION") || has("SSH_CLIENT") || has("SSH_TTY");
    let is_mosh = has("MOSH_IP") || has("MOSH_PORT");

    if (is_ssh || is_mosh) && !has_graphical_display {
        return OpenStatus {
            can_open: false,
            reason: Some("running over a remote terminal without a graphical display"),
        };
    }

    match platform {
        OpenPlatform::Linux if !has_graphical_display => OpenStatus {
            can_open: false,
            reason: Some("DISPLAY or WAYLAND_DISPLAY is not set"),
        },
        OpenPlatform::Macos | OpenPlatform::Linux | OpenPlatform::Windows => OpenStatus {
            can_open: true,
            reason: None,
        },
        OpenPlatform::Other => OpenStatus {
            can_open: false,
            reason: Some("unsupported platform"),
        },
    }
}

fn open_commands_for(platform: OpenPlatform, target: &str) -> Vec<OpenCommand> {
    match platform {
        OpenPlatform::Macos => vec![OpenCommand {
            program: "open",
            args: vec![target.to_string()],
        }],
        OpenPlatform::Linux => vec![
            OpenCommand {
                program: "xdg-open",
                args: vec![target.to_string()],
            },
            OpenCommand {
                program: "open",
                args: vec![target.to_string()],
            },
        ],
        OpenPlatform::Windows => vec![OpenCommand {
            program: "cmd",
            args: vec![
                "/C".to_string(),
                "start".to_string(),
                "".to_string(),
                target.to_string(),
            ],
        }],
        OpenPlatform::Other => Vec::new(),
    }
}

fn spawn_first(commands: Vec<OpenCommand>, label: &str, cwd: &Path) -> Result<(), String> {
    if commands.is_empty() {
        return Err("unsupported platform".to_string());
    }
    let mut last_err = None;
    for command in commands {
        match smelt_term::env::inherit(&mut std::process::Command::new(command.program))
            .args(command.args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => return Ok(()),
            Err(err) => last_err = Some(format!("{}: {err}", command.program)),
        }
    }
    Err(format!(
        "failed to launch {label}: {}",
        last_err.unwrap_or_else(|| "no launcher available".to_string())
    ))
}

fn validate_url(url: &str) -> Result<(), String> {
    let lower = url.to_ascii_lowercase();
    let allowed = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("file://");
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "open_url: refusing to open {url:?} (only http(s)/mailto/file schemes are allowed)"
        ))
    }
}

pub fn open_url(url: &str) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|error| format!("resolve launcher cwd: {error}"))?;
    open_url_in(url, &cwd)
}

pub fn open_url_in(url: &str, cwd: &Path) -> Result<(), String> {
    validate_url(url)?;
    spawn_first(
        open_commands_for(OpenPlatform::current(), url),
        "browser",
        cwd,
    )
}

pub fn open_url_if_available(url: &str) -> OpenResult {
    let Ok(cwd) = std::env::current_dir() else {
        return OpenResult::Failed("could not resolve launcher cwd".into());
    };
    open_url_if_available_in(url, &cwd)
}

pub fn open_url_if_available_in(url: &str, cwd: &Path) -> OpenResult {
    open_with_status(open_status(), || open_url_in(url, cwd))
}

/// Open the file at `path` in the application the system picks for it.
pub fn open_path_if_available_in(path: &Path, cwd: &Path) -> OpenResult {
    open_with_status(open_status(), || {
        // An absolute path is never mistaken for a launcher option.
        let path = std::path::absolute(cwd.join(path)).map_err(|err| err.to_string())?;
        spawn_first(
            open_commands_for(OpenPlatform::current(), &path.to_string_lossy()),
            "application",
            cwd,
        )
    })
}

fn open_with_status(status: OpenStatus, opener: impl FnOnce() -> Result<(), String>) -> OpenResult {
    if !status.can_open() {
        return OpenResult::Unavailable(status.reason().unwrap_or("auto-open unavailable"));
    }
    match opener() {
        Ok(()) => OpenResult::Opened,
        Err(err) => OpenResult::Failed(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn open_status_detects_linux_display_headless_and_ssh() {
        assert!(!open_status_for(OpenPlatform::Linux, env_with(&[])).can_open());
        assert_eq!(
            open_status_for(OpenPlatform::Linux, env_with(&[])).reason(),
            Some("DISPLAY or WAYLAND_DISPLAY is not set")
        );
        assert!(open_status_for(
            OpenPlatform::Linux,
            env_with(&[("WAYLAND_DISPLAY", "wayland-1")])
        )
        .can_open());

        let ssh = open_status_for(
            OpenPlatform::Linux,
            env_with(&[("SSH_CONNECTION", "client server")]),
        );
        assert!(!ssh.can_open());
        assert_eq!(
            ssh.reason(),
            Some("running over a remote terminal without a graphical display")
        );

        let mosh = open_status_for(OpenPlatform::Linux, env_with(&[("MOSH_IP", "host")]));
        assert!(!mosh.can_open());
        assert_eq!(
            mosh.reason(),
            Some("running over a remote terminal without a graphical display")
        );
    }

    #[test]
    fn open_status_allows_local_macos_and_windows() {
        assert!(open_status_for(OpenPlatform::Macos, env_with(&[])).can_open());
        assert!(open_status_for(OpenPlatform::Windows, env_with(&[])).can_open());
        assert!(!open_status_for(OpenPlatform::Other, env_with(&[])).can_open());
    }

    #[test]
    fn open_with_status_reports_unavailable_without_opening() {
        let result = open_with_status(OpenStatus::new(false, Some("headless")), || {
            panic!("opener should not be called")
        });

        assert_eq!(result, OpenResult::Unavailable("headless"));
    }

    #[test]
    fn open_with_status_reports_opened() {
        let result = open_with_status(OpenStatus::new(true, None), || Ok(()));

        assert_eq!(result, OpenResult::Opened);
    }

    #[test]
    fn open_with_status_reports_open_failure() {
        let result = open_with_status(OpenStatus::new(true, None), || {
            Err("missing opener".to_string())
        });

        assert_eq!(result, OpenResult::Failed("missing opener".to_string()));
    }

    #[test]
    fn validate_url_rejects_non_user_facing_schemes() {
        assert!(validate_url("https://example.test").is_ok());
        assert!(validate_url("http://example.test").is_ok());
        assert!(validate_url("mailto:test@example.test").is_ok());
        assert!(validate_url("file:///tmp/example.html").is_ok());
        assert!(validate_url("javascript:alert(1)").is_err());
        assert!(validate_url("-bad").is_err());
    }

    #[test]
    fn open_commands_match_platform() {
        assert_eq!(
            open_commands_for(OpenPlatform::Macos, "https://example.test"),
            vec![OpenCommand {
                program: "open",
                args: vec!["https://example.test".to_string()]
            }]
        );
        assert_eq!(
            open_commands_for(OpenPlatform::Linux, "https://example.test"),
            vec![
                OpenCommand {
                    program: "xdg-open",
                    args: vec!["https://example.test".to_string()]
                },
                OpenCommand {
                    program: "open",
                    args: vec!["https://example.test".to_string()]
                }
            ]
        );
        assert_eq!(
            open_commands_for(OpenPlatform::Windows, "https://example.test"),
            vec![OpenCommand {
                program: "cmd",
                args: vec![
                    "/C".to_string(),
                    "start".to_string(),
                    "".to_string(),
                    "https://example.test".to_string()
                ]
            }]
        );
        assert_eq!(
            open_commands_for(OpenPlatform::Other, "https://example.test"),
            Vec::<OpenCommand>::new()
        );
    }
}
