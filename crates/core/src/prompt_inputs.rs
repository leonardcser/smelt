//! On-disk inputs that feed the agent's system prompt and tool surface: read
//! at startup, and again on `/reload` or when the session moves.

use crate::env::RuntimeEnv;
use crate::skills::SkillLoader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What the command line puts in place of smelt's own system prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SystemPrompt {
    #[default]
    Builtin,
    /// No prompt, and no `AGENTS.md` either.
    Empty,
    Text(String),
    File(PathBuf),
}

#[derive(Clone)]
pub struct PromptInputs {
    env: Arc<RuntimeEnv>,
    system_prompt: SystemPrompt,
    /// The rendered `AGENTS.md` files.
    pub instructions: Option<protocol::Instructions>,
    /// Replaces the built-in system prompt.
    pub system_prompt_override: Option<String>,
    pub skills: Arc<SkillLoader>,
}

impl PromptInputs {
    /// Inputs that nothing was read for yet.
    pub fn unread(env: Arc<RuntimeEnv>, system_prompt: SystemPrompt) -> Self {
        Self {
            env,
            system_prompt,
            instructions: None,
            system_prompt_override: None,
            skills: Arc::default(),
        }
    }

    /// Reads every input for the working directory of `env`.
    pub fn read(env: Arc<RuntimeEnv>, system_prompt: SystemPrompt) -> Result<Self, String> {
        let cwd = env.cwd();
        let mut inputs = Self::unread(env, system_prompt);
        inputs.refresh(&cwd)?;
        Ok(inputs)
    }

    /// Reads every input again, for `cwd`. A system prompt that cannot be read
    /// stays what it was.
    pub fn refresh(&mut self, cwd: &Path) -> Result<(), String> {
        self.instructions = match self.system_prompt {
            SystemPrompt::Empty => None,
            _ => crate::instructions::load(self.env.config_dir(), cwd),
        };
        self.skills = Arc::new(SkillLoader::read(&self.env, cwd));
        self.system_prompt_override = match &self.system_prompt {
            SystemPrompt::Builtin => None,
            SystemPrompt::Empty => Some(String::new()),
            SystemPrompt::Text(text) => Some(text.clone()),
            SystemPrompt::File(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|error| format!("read system prompt {}: {error}", path.display()))?;
                Some(text)
            }
        };
        Ok(())
    }

    pub fn instructions_text(&self) -> Option<&str> {
        self.instructions
            .as_ref()
            .map(|instructions| instructions.text.as_str())
    }
}
