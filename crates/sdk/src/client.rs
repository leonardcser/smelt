use crate::{
    kernel::{ask, Ask, CombinedHooks, TurnSettings},
    llm::ProviderClient,
    Agent, CancellationToken, Content, Hooks, Message, ModelError, ModelErrorKind, ModelTarget,
    TurnEvent,
};
use serde::de::DeserializeOwned;
use std::time::Duration;

/// Shared transport. Clones reuse the underlying connection pool.
#[derive(Clone)]
pub struct Client(ProviderClient);

impl Default for Client {
    fn default() -> Self {
        Self(ProviderClient::new(smelt_llm::http_client()))
    }
}

impl From<ProviderClient> for Client {
    fn from(client: ProviderClient) -> Self {
        Self(client)
    }
}

impl Client {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn agent(&self, model: &ModelTarget) -> Agent {
        Agent::new(self.0.clone(), model.clone())
    }

    /// One stateless request, with no tools, history, or events by default.
    pub fn ask(&self, model: &ModelTarget, input: impl Into<String>) -> Inference {
        Inference {
            client: self.0.clone(),
            request: Ask::new(
                TurnSettings::new(model.clone()),
                vec![Message::user(Content::text(input.into()))],
            ),
            timeout: None,
            cancel: CancellationToken::new(),
            hooks: CombinedHooks::default(),
            observers: Observers::default(),
        }
    }
}

/// Identity of the operation that emitted an event. One-shot inference
/// and manual compaction have no turn ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventContext<'a> {
    pub session_id: &'a str,
    pub turn_id: Option<u64>,
}

type Observer = Box<dyn Fn(EventContext<'_>, &TurnEvent) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Observers(Vec<Observer>);

impl Observers {
    pub fn push(&mut self, observer: Observer) {
        self.0.push(observer);
    }

    pub fn scoped(&self, session_id: &str, turn_id: Option<u64>) -> impl Fn(TurnEvent) + '_ {
        let session_id = session_id.to_owned();
        move |event| {
            let context = EventContext {
                session_id: &session_id,
                turn_id,
            };
            for observer in &self.0 {
                observer(context, &event);
            }
        }
    }
}

/// Per-request options override a copy of the original model configuration.
pub struct Inference {
    client: ProviderClient,
    request: Ask,
    timeout: Option<Duration>,
    cancel: CancellationToken,
    hooks: CombinedHooks,
    observers: Observers,
}

pub(crate) fn answer_text(reply: Message) -> Result<String, ModelError> {
    reply
        .content
        .map(|content| content.text_content().into_owned())
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| ModelError::empty_answer(None))
}

impl Inference {
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.request.settings.system_prompt = prompt.into();
        self
    }
    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.request.settings.session_id = id.into();
        self
    }
    pub fn reasoning_effort(mut self, effort: protocol::ReasoningEffort) -> Self {
        self.request.settings.reasoning_effort = effort;
        self
    }
    pub fn temperature(mut self, value: f64) -> Self {
        self.request.settings.model.config.temperature = Some(value);
        self
    }
    pub fn max_tokens(mut self, value: u32) -> Self {
        self.request.settings.model.config.max_tokens = Some(value);
        self
    }
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = Some(duration);
        self
    }
    pub fn cancel(mut self, token: CancellationToken) -> Self {
        self.cancel = token.child_token();
        self
    }
    pub fn hooks(mut self, hooks: impl Hooks + 'static) -> Self {
        self.hooks = self.hooks.with(hooks);
        self
    }
    pub fn on_event(
        mut self,
        observer: impl Fn(EventContext<'_>, &TurnEvent) + Send + Sync + 'static,
    ) -> Self {
        self.observers.push(Box::new(observer));
        self
    }
    /// Return the complete message, including any reasoning and tool calls.
    pub async fn run(self) -> Result<Message, ModelError> {
        let events = self
            .observers
            .scoped(&self.request.settings.session_id, None);
        let response = ask(
            self.request,
            &self.client,
            &self.cancel,
            &events,
            &self.hooks,
        );
        match self.timeout {
            None => response.await,
            Some(limit) => tokio::time::timeout(limit, response).await.map_err(|_| {
                self.cancel.cancel();
                ModelError {
                    kind: ModelErrorKind::Cancelled,
                    message: "inference timed out".into(),
                }
            })?,
        }
    }
    pub async fn text(self) -> Result<String, ModelError> {
        answer_text(self.run().await?)
    }
    /// Request schema enforcement on providers that support it. Unsupported
    /// models may return unconstrained text; `json` always checks it locally.
    pub fn response_format(mut self, name: impl Into<String>, schema: serde_json::Value) -> Self {
        self.request.response_format = Some(protocol::AskResponseFormat {
            name: name.into(),
            schema,
        });
        self
    }

    /// Decode an answer as JSON, returning `InvalidResponse` on mismatch.
    pub async fn json<T: DeserializeOwned>(self) -> Result<T, ModelError> {
        serde_json::from_str(&self.text().await?).map_err(|error| ModelError {
            kind: ModelErrorKind::InvalidResponse,
            message: error.to_string(),
        })
    }
}
