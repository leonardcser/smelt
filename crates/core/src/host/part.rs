//! What Lua may do with the part of smelt it runs in.

/// How the process exits, from `smelt.quit(opts)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: i32,
    /// Goes to stderr.
    pub message: Option<String>,
}

impl ExitStatus {
    pub fn failure(message: String) -> Self {
        Self {
            code: 1,
            message: Some(message),
        }
    }
}

/// The part of smelt that Lua runs in: a session, or a UI that shows one.
pub trait LuaPart {
    /// Ends it after the current handler, with `status` if given.
    fn quit(&mut self, status: Option<ExitStatus>);

    /// Keeps the session running without the UI, which shows the session
    /// `next` instead if given.
    fn detach(&mut self, next: Option<String>) -> Result<(), String>;

    /// Reads the config again. Returns whether this call asked for it first.
    fn reload(&mut self, now: bool) -> bool;

    /// Goes on in a new process.
    fn restart(&mut self, now: bool) -> Result<(), String>;

    /// Forgets a restart that still waits. Returns whether there was one.
    fn withdraw_restart(&mut self) -> bool;

    /// Shows the session `id` where this one shows.
    fn show_session(&mut self, id: String) -> Result<(), String>;

    /// Lua changed a setting while it runs.
    fn settings_written(&mut self);
}
