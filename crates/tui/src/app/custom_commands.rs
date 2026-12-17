//! Custom-command data shared by queued and immediately submitted turns.

#[derive(Debug, Clone, Default)]
pub struct CommandOverrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub min_p: Option<f64>,
    pub repeat_penalty: Option<f64>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CustomCommand {
    pub name: String,
    pub display: String,
    pub body: String,
    pub overrides: CommandOverrides,
}

impl CustomCommand {
    pub(super) fn into_turn_parts(self) -> (String, String, super::CommandScope) {
        let scope = super::CommandScope {
            name: Some(self.name),
            overrides: self.overrides,
        };
        (format!("/{}", self.display), self.body, scope)
    }
}
