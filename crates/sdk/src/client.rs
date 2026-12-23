use crate::{
    kernel::{ask, Ask, CombinedHooks},
    llm::ProviderClient,
    Agent, CancellationToken, Message, ModelError, ModelErrorKind, ModelTarget, TurnEvent,
};
use serde::de::DeserializeOwned;
use std::{sync::Arc, time::Duration};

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

    /// One stateless request with default settings. To change any, use
    /// [`Agent::ask`] with an empty history.
    pub fn ask(&self, model: &ModelTarget, input: impl Into<String>) -> Inference {
        self.agent(model).ask(&[], input)
    }
}

/// Identity of the operation that emitted an event. Side questions and
/// summaries made outside a turn have no turn ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventContext<'a> {
    pub session_id: &'a str,
    pub turn_id: Option<u64>,
}

type Observer = Arc<dyn Fn(EventContext<'_>, &TurnEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct Observers(Vec<Observer>);

impl Observers {
    pub fn push(
        &mut self,
        observer: impl Fn(EventContext<'_>, &TurnEvent) + Send + Sync + 'static,
    ) {
        self.0.push(Arc::new(observer));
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

/// One request that runs no tools, with the settings of the [`Agent`] that made
/// it.
pub struct Inference {
    client: ProviderClient,
    request: Ask,
    timeout: Option<Duration>,
    cancel: CancellationToken,
    hooks: CombinedHooks,
    observers: Observers,
}

impl Inference {
    pub(crate) fn new(agent: Agent, messages: Vec<Message>) -> Self {
        Self {
            client: agent.client,
            request: Ask::new(agent.settings, messages),
            timeout: None,
            cancel: CancellationToken::new(),
            hooks: agent.hooks,
            observers: agent.observers,
        }
    }
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = Some(duration);
        self
    }
    pub fn cancel(mut self, token: CancellationToken) -> Self {
        self.cancel = token.child_token();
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
        self.run()
            .await?
            .content
            .map(|content| content.text_content().into_owned())
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| ModelError::empty_answer(None))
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
