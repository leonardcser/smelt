//! Fakes for the kernel's unit tests.

use crate::services::{AllowAll, NoHooks, NoTools};
use crate::turn::Runner;
use protocol::{EngineEvent, ModelConfig, ModelTarget};
use std::collections::VecDeque;
use std::sync::Mutex;

/// Keeps the events a test emits, oldest first.
#[derive(Default)]
pub(crate) struct Recorder(Mutex<VecDeque<EngineEvent>>);

impl Recorder {
    pub(crate) fn push(&self, event: EngineEvent) {
        self.0.lock().unwrap().push_back(event);
    }

    pub(crate) fn try_recv(&self) -> Result<EngineEvent, ()> {
        self.0.lock().unwrap().pop_front().ok_or(())
    }
}

pub(crate) fn model_target() -> ModelTarget {
    ModelTarget {
        model: "m".into(),
        api_base: "https://x/".into(),
        api_key: "k".into(),
        provider_type: "openai".into(),
        provider: "openai".into(),
        config: ModelConfig::default(),
        agent: None,
    }
}

/// Runs `f` on a turn with system prompt "sys", no tools and no hooks.
pub(crate) fn with_runner(f: impl FnOnce(&mut Runner<'_>)) {
    let (_controls_tx, mut controls) = tokio::sync::mpsc::unbounded_channel();
    let events = |_: EngineEvent| {};
    let clock = protocol::clock::RealClock;
    let target = model_target();
    let mut runner = Runner::new(
        crate::Turn {
            turn_id: 1,
            session_id: "s".into(),
            history: Vec::new(),
            coordinates: protocol::ModelHistoryCoordinates::canonical(),
            input: protocol::StartTurnInput::user(protocol::Content::text("")),
            system_prompt: "sys".into(),
            reasoning_effort: protocol::ReasoningEffort::Off,
            fast_mode: false,
            request_config: protocol::RequestRuntimeConfig::default(),
            model: target,
        },
        crate::Services {
            client: smelt_llm::ProviderClient::new(smelt_llm::http_client()),
            clock: &clock,
            tools: &NoTools,
            policy: &AllowAll,
            hooks: &NoHooks,
            events: &events,
        },
        &mut controls,
    );
    f(&mut runner);
}
