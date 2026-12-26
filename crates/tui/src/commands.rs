use crate::app::{QueueStage, TuiApp};
use smelt_core::commands::{parse_command_line, ParsedCommand};
use smelt_core::part::Part;

/// Where the user typed a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandSource {
    /// The prompt, with when the running turn takes what goes to the session.
    Prompt(QueueStage),
    Cmdline,
}

impl CommandSource {
    fn stage(self) -> QueueStage {
        match self {
            Self::Prompt(stage) => stage,
            Self::Cmdline => QueueStage::Turn,
        }
    }
}

pub(crate) fn prompt_quit_alias(line: &str) -> bool {
    let ParsedCommand::Ex { name, bang: _, arg } = parse_command_line(line) else {
        return false;
    };
    arg.is_none() && matches!(name, "q" | "quit" | "qa" | "qall" | "quitall" | "wq" | "x")
}

fn parse_from(source: CommandSource, line: &str) -> ParsedCommand<'_> {
    if matches!(source, CommandSource::Prompt(_))
        && smelt_buffer::text::trim_start_whitespace(line).starts_with(':')
        && !prompt_quit_alias(line)
    {
        return ParsedCommand::Bare {
            text: smelt_buffer::text::trim_whitespace(line),
        };
    }
    parse_command_line(line)
}

impl TuiApp {
    /// Run a line typed into the prompt or the cmdline.
    pub(crate) fn run_command_line(&mut self, line: &str, source: CommandSource) {
        let _perf = smelt_perf::perf::begin("cmd:dispatch");
        match parse_from(source, line) {
            ParsedCommand::Empty | ParsedCommand::Bare { .. } => {}
            ParsedCommand::Shell { script } => {
                self.run_in_session(format!("!{script}"), source.stage());
            }
            ParsedCommand::Slash { name, arg } => self.run_command(name, arg, source),
            ParsedCommand::Ex { name, bang, arg } => {
                if !self.with_ui_lua(|lua| lua.dispatch_ex(name, bang, arg)) {
                    self.run_ex_command(name, arg, source);
                }
            }
        }
    }

    fn run_ex_command(&mut self, name: &str, arg: Option<&str>, source: CommandSource) {
        match smelt_buffer::text::trim_whitespace(name) {
            "q" | "quit" | "wq" | "x" => self.quit_focused_context_or_app(),
            "qa" | "qall" | "quitall" => {
                if self.confirm_quit() {
                    self.request_quit(None);
                }
            }
            "close" => {
                if !self.close_focused_context() {
                    self.notify_error("no focused window to close".into());
                }
            }
            "e" => self.run_command("edit", arg, source),
            "!" => self.run_command("shell", arg, source),
            name => self.run_command(name, arg, source),
        }
    }

    /// Runs a command here, or in the session if it belongs there.
    fn run_command(&mut self, name: &str, arg: Option<&str>, source: CommandSource) {
        if self.viewer().is_some() && self.lua.command_in_session(name) {
            let arg = arg.map(|arg| format!(" {arg}")).unwrap_or_default();
            self.run_in_session(format!("/{name}{arg}"), source.stage());
            return;
        }
        if !self.with_ui_lua(|lua| lua.run_command(name, arg.map(str::to_owned))) {
            let prefix = match source {
                CommandSource::Prompt(_) => '/',
                CommandSource::Cmdline => ':',
            };
            self.notify_error(format!("unknown command: {prefix}{name}"));
        }
        self.drain_signals_pending();
        self.flush_lua_callbacks();
    }

    pub(crate) fn has_command_name(&self, name: &str) -> bool {
        !name.is_empty() && self.lua.has_command(name)
    }

    pub(crate) fn quit_focused_context_or_app(&mut self) {
        if !self.close_focused_context() && self.confirm_quit() {
            self.request_quit(None);
        }
    }

    pub(crate) fn close_focused_context(&mut self) -> bool {
        let Some(overlay) = self.ui.focused_overlay() else {
            return false;
        };
        self.close_overlay(overlay);
        true
    }
}

#[cfg(test)]
mod tests;
