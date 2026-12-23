//! MCP servers reached over Streamable HTTP: each message is a POST, answered
//! with JSON or a stream of events. smelt opens no stream of its own to listen
//! on, since it needs nothing a server sends unasked.

use crate::client::{initialize_params, INITIALIZE, INITIALIZED};
use crate::unicode::repair_json;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use reqwest::{redirect, Response, StatusCode, Url};
use serde_json::{json, Value};
use smelt_jsonrpc::{self as jsonrpc, ndjson::MAX_FRAME_BYTES};
use smelt_llm::sse;
use std::collections::HashMap;
use std::error::Error;
use std::time::Duration;
use tokio::sync::Mutex;

const SESSION_ID: HeaderName = HeaderName::from_static("mcp-session-id");
const PROTOCOL_VERSION: HeaderName = HeaderName::from_static("mcp-protocol-version");

/// How long a server may take to accept a message that has no result.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long closing waits for the server to end the session.
const END_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REDIRECTS: usize = 5;
/// How much of an error response is worth showing.
const ERROR_BODY_BYTES: usize = 300;

/// What the server agreed to in `initialize`.
#[derive(Clone, Default)]
struct Session {
    id: Option<HeaderValue>,
    protocol_version: Option<HeaderValue>,
    /// Which `initialize` this is from, to tell a renewed session apart.
    generation: u64,
}

pub(crate) struct HttpServer {
    client: reqwest::Client,
    url: Url,
    session: Mutex<Session>,
}

impl HttpServer {
    pub(crate) fn new(url: &str, headers: &HashMap<String, String>) -> Result<Self, String> {
        let url = Url::parse(url).map_err(|error| format!("invalid url: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("invalid url: it must start with http:// or https://".into());
        }
        let mut defaults = HeaderMap::new();
        for (name, value) in headers {
            let header =
                HeaderName::try_from(name).map_err(|_| format!("invalid header name `{name}`"))?;
            let mut value = HeaderValue::try_from(value)
                .map_err(|_| format!("invalid value for header `{name}`"))?;
            value.set_sensitive(true);
            defaults.insert(header, value);
        }
        let client = smelt_llm::http_client_builder()
            .default_headers(defaults)
            .redirect(same_origin_redirects())
            .build()
            .map_err(describe)?;
        Ok(Self {
            client,
            url,
            session: Mutex::default(),
        })
    }

    /// Where the server is, without the parts of its URL that may be secret.
    pub(crate) fn location(&self) -> String {
        format!(
            "{}{}",
            self.url.origin().ascii_serialization(),
            self.url.path()
        )
    }

    /// Sends a request and hands `receive` every message of the response, up
    /// to and including the request's own answer.
    pub(crate) async fn request(
        &self,
        message: &Value,
        receive: impl FnMut(Value),
    ) -> Result<(), String> {
        if message["method"] == INITIALIZE {
            let opened = self.open(message, receive).await?;
            self.replace(&mut *self.session.lock().await, opened);
            return Ok(());
        }
        let response = self.post(message).await?;
        read_answer(response, &message["id"], receive).await
    }

    /// Sends a message that gets no answer. The server misses it if this fails.
    pub(crate) async fn notify(&self, message: &Value) {
        let sent = tokio::time::timeout(NOTIFY_TIMEOUT, self.post(message)).await;
        let error = match sent {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => error,
            Err(_) => "timed out".into(),
        };
        protocol::log::entry(
            protocol::log::Level::Warn,
            "mcp_notify_error",
            &json!({"server": self.location(), "method": message["method"], "error": error}),
        );
    }

    /// Tells the server smelt is done with the session. A server that does not
    /// support this refuses, which changes nothing.
    pub(crate) async fn end_session(&self) {
        let session = self.session.lock().await.clone();
        if session.id.is_some() {
            let _ = self
                .client
                .delete(self.url.clone())
                .headers(session.headers())
                .timeout(END_TIMEOUT)
                .send()
                .await;
        }
    }

    /// Posts `message`, in a new session if the server forgot the old one.
    async fn post(&self, message: &Value) -> Result<Response, String> {
        let session = self.session.lock().await.clone();
        let response = self.send(&session, message).await?;
        if response.status() == StatusCode::NOT_FOUND && session.id.is_some() {
            let session = self.renew(session.generation).await?;
            return accepted(self.send(&session, message).await?).await;
        }
        accepted(response).await
    }

    async fn send(&self, session: &Session, message: &Value) -> Result<Response, String> {
        self.client
            .post(self.url.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .headers(session.headers())
            .json(message)
            .send()
            .await
            .map_err(describe)
    }

    /// The session after `expired`. Callers that find the same one expired
    /// share its replacement.
    async fn renew(&self, expired: u64) -> Result<Session, String> {
        let mut session = self.session.lock().await;
        if session.generation == expired {
            let initialize = jsonrpc::request(0, INITIALIZE, initialize_params());
            let opened = self.open(&initialize, |_| {}).await?;
            let initialized = jsonrpc::notification(INITIALIZED, Value::Null);
            accepted(self.send(&opened, &initialized).await?).await?;
            self.replace(&mut session, opened);
        }
        Ok(session.clone())
    }

    fn replace(&self, session: &mut Session, opened: Session) {
        *session = Session {
            generation: session.generation + 1,
            ..opened
        };
    }

    async fn open(
        &self,
        initialize: &Value,
        mut receive: impl FnMut(Value),
    ) -> Result<Session, String> {
        let response = accepted(self.send(&Session::default(), initialize).await?).await?;
        let mut session = Session {
            id: response.headers().get(SESSION_ID).cloned(),
            ..Session::default()
        };
        read_answer(response, &initialize["id"], |frame| {
            if let Some(version) = frame["result"]["protocolVersion"].as_str() {
                session.protocol_version = HeaderValue::try_from(version).ok();
            }
            receive(frame);
        })
        .await?;
        Ok(session)
    }
}

impl Session {
    fn headers(&self) -> HeaderMap {
        [
            (SESSION_ID, &self.id),
            (PROTOCOL_VERSION, &self.protocol_version),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value.clone()?)))
        .collect()
    }
}

/// Follows redirects only within the server's origin, since the configured
/// headers may hold credentials.
fn same_origin_redirects() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if same_origin && attempt.previous().len() <= MAX_REDIRECTS {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

async fn accepted(mut response: Response) -> Result<Response, String> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(
            "the server needs credentials (HTTP 401): set an Authorization header in `headers`"
                .into(),
        );
    }
    if status.is_redirection() {
        return Err(format!(
            "the server redirects elsewhere (HTTP {}): set `url` to its new address",
            status.as_u16()
        ));
    }
    let mut body = Vec::new();
    while body.len() < ERROR_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) | Err(_) => break,
        }
    }
    let body = String::from_utf8_lossy(&body);
    let body = smelt_text::slice(body.trim(), 0..ERROR_BODY_BYTES);
    let separator = if body.is_empty() { "" } else { ": " };
    Err(format!("HTTP {status}{separator}{body}"))
}

/// Hands `receive` the messages of `response` until the answer to `id`.
async fn read_answer(
    mut response: Response,
    id: &Value,
    mut receive: impl FnMut(Value),
) -> Result<(), String> {
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut answered = false;
    let mut receive = |data: &[u8]| {
        // Data that is not JSON answers nothing.
        if let Ok(frame) = serde_json::from_slice::<Value>(&repair_json(data)) {
            answered |= frame.get("method").is_none() && frame["id"] == *id;
            receive(frame);
        }
        answered
    };
    if content_type.starts_with("text/event-stream") {
        let mut events = sse::Decoder::default();
        while let Some(chunk) = response.chunk().await.map_err(describe)? {
            events.push(&chunk);
            while let Some(event) = events.next_event() {
                if receive(&event.data) {
                    return Ok(());
                }
            }
            if events.buffered_bytes() > MAX_FRAME_BYTES {
                return Err(TOO_LARGE.into());
            }
        }
    } else if content_type.starts_with("application/json") {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(describe)? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_FRAME_BYTES {
                return Err(TOO_LARGE.into());
            }
        }
        if receive(&body) {
            return Ok(());
        }
    } else {
        return Err(format!(
            "the server answered with `{content_type}`, not an MCP message"
        ));
    }
    Err("the server ended its response without an answer".into())
}

const TOO_LARGE: &str = "the server's message is too large";

/// The error and its causes, without the URL: its query may hold a key.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{McpManager, McpServerConfig, McpStatus, McpTransportConfig};
    use std::path::Path;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    /// One request as the server got it.
    #[derive(Clone, Debug)]
    struct Received {
        method: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    impl Received {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        fn rpc(&self) -> &str {
            self.body["method"].as_str().unwrap_or_default()
        }
    }

    fn reply(status: &str, headers: &str, body: &str) -> String {
        let length = body.len();
        format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {length}\r\n{headers}\r\n{body}")
    }

    fn json_reply(headers: &str, request: &Received, result: Value) -> String {
        let body = json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result});
        reply(
            "200 OK",
            &format!("Content-Type: application/json\r\n{headers}"),
            &body.to_string(),
        )
    }

    fn event_reply(messages: &[Value]) -> String {
        let events: String = messages
            .iter()
            .map(|message| format!("event: message\ndata: {message}\n\n"))
            .collect();
        reply("200 OK", "Content-Type: text/event-stream\r\n", &events)
    }

    /// Answers what every test server is asked: the handshake, in session
    /// `session`, and one tool `echo`.
    fn basics(request: &Received, session: &str) -> String {
        match request.rpc() {
            "initialize" => json_reply(
                &format!("Mcp-Session-Id: {session}\r\n"),
                request,
                json!({"protocolVersion": "2025-06-18", "instructions": "be nice"}),
            ),
            "tools/list" => json_reply(
                "",
                request,
                json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
            ),
            _ => reply("202 Accepted", "", ""),
        }
    }

    /// Serves `respond` and records what it was asked. Returns the server's URL.
    async fn serve(
        mut respond: impl FnMut(&Received) -> String + Send + 'static,
    ) -> (String, Arc<StdMutex<Vec<Received>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp?key=secret", listener.local_addr().unwrap());
        let log = Arc::new(StdMutex::new(Vec::new()));
        let requests = Arc::clone(&log);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut head = Vec::new();
                loop {
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    head.push(line.trim().to_owned());
                }
                if head.is_empty() {
                    continue;
                }
                let headers: HashMap<_, _> = head[1..]
                    .iter()
                    .filter_map(|line| line.split_once(": "))
                    .map(|(name, value)| (name.to_lowercase(), value.to_owned()))
                    .collect();
                let length = headers
                    .get("content-length")
                    .map_or(0, |length| length.parse().unwrap());
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let received = Received {
                    method: head[0].split(' ').next().unwrap().to_owned(),
                    headers,
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                };
                requests.lock().unwrap().push(received.clone());
                let response = respond(&received);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, log)
    }

    fn config(url: &str) -> HashMap<String, McpServerConfig> {
        HashMap::from([(
            "web".into(),
            McpServerConfig {
                description: String::new(),
                enabled: true,
                timeout: 10_000,
                transport: McpTransportConfig::Http {
                    url: url.into(),
                    headers: HashMap::from([("Authorization".into(), "Bearer token".into())]),
                },
            },
        )])
    }

    async fn connect(url: &str) -> Arc<McpManager> {
        McpManager::start(&config(url), Path::new("/")).await
    }

    fn error_of(manager: &McpManager) -> String {
        match manager.server("web").unwrap().status() {
            McpStatus::Error { message, .. } => message,
            status => panic!("expected an error, got {status:?}"),
        }
    }

    fn called(request: &Received, text: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": request.body["id"], "result": {"content": [{"type": "text", "text": text}]}})
    }

    #[tokio::test]
    async fn tools_are_called_in_one_session_that_closing_ends() {
        let (url, log) = serve(|request| match request.rpc() {
            "tools/call" => event_reply(&[
                json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}}),
                json!({"jsonrpc": "2.0", "id": "alive", "method": "ping"}),
                called(request, "echoed"),
            ]),
            _ => basics(request, "one"),
        })
        .await;
        let manager = connect(&url).await;
        assert_eq!(
            manager.prompt_section().as_deref(),
            Some("# MCP servers\n\nHow each server says to use its tools:\n\n## web\n\nbe nice")
        );

        let output = manager.call("web_echo", json!({})).await.unwrap();
        assert_eq!(output.text, "echoed");
        let pong = |request: &Received| request.body["id"] == "alive";
        while !log.lock().unwrap().iter().any(pong) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        manager.reconcile(HashMap::new(), "/".into()).await;

        let log = log.lock().unwrap().clone();
        assert_eq!(log[0].rpc(), "initialize");
        assert_eq!(log[0].header("mcp-session-id"), None);
        assert_eq!(log[1].rpc(), "notifications/initialized");
        for request in &log[1..] {
            assert_eq!(request.header("mcp-session-id"), Some("one"));
            assert_eq!(request.header("mcp-protocol-version"), Some("2025-06-18"));
        }
        for request in &log {
            assert_eq!(request.header("authorization"), Some("Bearer token"));
        }
        assert_eq!(log.last().unwrap().method, "DELETE");
    }

    #[tokio::test]
    async fn a_call_in_a_forgotten_session_runs_in_a_new_one() {
        let mut sessions = 0;
        let (url, log) = serve(move |request| match request.rpc() {
            "initialize" => {
                sessions += 1;
                basics(request, &sessions.to_string())
            }
            "tools/call" if request.header("mcp-session-id") == Some("1") => {
                reply("404 Not Found", "", "")
            }
            "tools/call" => event_reply(&[called(request, "echoed")]),
            _ => basics(request, ""),
        })
        .await;
        let manager = connect(&url).await;

        let calls = tokio::join!(
            manager.call("web_echo", json!({})),
            manager.call("web_echo", json!({}))
        );
        assert_eq!(calls.0.unwrap().text, "echoed");
        assert_eq!(calls.1.unwrap().text, "echoed");
        let log = log.lock().unwrap();
        let opened = log.iter().filter(|request| request.rpc() == "initialize");
        assert_eq!(opened.count(), 2);
    }

    #[tokio::test]
    async fn a_failed_call_leaves_the_server_usable() {
        let mut calls = 0;
        let (url, _) = serve(move |request| match request.rpc() {
            "tools/call" => {
                calls += 1;
                match calls {
                    1 => reply("500 Internal Server Error", "", "out of order"),
                    2 => event_reply(&[]),
                    _ => event_reply(&[called(request, "echoed")]),
                }
            }
            _ => basics(request, "one"),
        })
        .await;
        let manager = connect(&url).await;

        let error = manager.call("web_echo", json!({})).await.unwrap_err();
        assert!(
            error.ends_with("HTTP 500 Internal Server Error: out of order"),
            "{error}"
        );
        let error = manager.call("web_echo", json!({})).await.unwrap_err();
        assert!(
            error.ends_with("ended its response without an answer"),
            "{error}"
        );
        let output = manager.call("web_echo", json!({})).await.unwrap();
        assert_eq!(output.text, "echoed");
    }

    #[tokio::test]
    async fn refused_credentials_are_explained_and_reconciling_tries_again() {
        let mut refused = false;
        let (url, _) = serve(move |request| {
            if !std::mem::replace(&mut refused, true) {
                return reply("401 Unauthorized", "", "");
            }
            basics(request, "one")
        })
        .await;
        let manager = connect(&url).await;
        assert!(error_of(&manager).contains("Authorization"));

        manager.reconcile(config(&url), "/".into()).await;
        let status = manager.server("web").unwrap().status();
        assert!(matches!(status, McpStatus::Connected { .. }), "{status:?}");
    }

    #[tokio::test]
    async fn credentials_do_not_follow_a_redirect_to_another_origin() {
        let (elsewhere, log) = serve(|request| basics(request, "one")).await;
        let (url, _) = serve(move |_| {
            reply(
                "307 Temporary Redirect",
                &format!("Location: {elsewhere}\r\n"),
                "",
            )
        })
        .await;
        let manager = connect(&url).await;
        assert!(error_of(&manager).contains("redirects elsewhere"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connection_errors_do_not_show_the_urls_query() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp?key=secret", listener.local_addr().unwrap());
        drop(listener);
        let manager = connect(&url).await;
        let error = error_of(&manager);
        assert!(!error.contains("secret"), "{error}");
    }
}
