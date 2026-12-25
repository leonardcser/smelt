//! The client side of an MCP connection: the `initialize` handshake, requests
//! sharing one stream pair, and answers to what the server asks of smelt.

use crate::http::HttpServer;
use crate::schema::{
    CallToolResult, InitializeResult, ListToolsResult, Tool, KNOWN_PROTOCOL_VERSIONS,
    PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use smelt_jsonrpc::{self as jsonrpc, Incoming, RpcError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

/// Pages `tools/list` may take before smelt gives up on a server that never
/// stops returning a cursor.
const MAX_TOOL_PAGES: usize = 64;

/// How the server is named in transport errors.
const PEER_NAME: &str = "the server";

/// Why requests fail once smelt has closed the connection.
const CLOSED: &str = "the connection was closed";

pub(crate) const INITIALIZE: &str = "initialize";
pub(crate) const INITIALIZED: &str = "notifications/initialized";
const CANCELLED: &str = "notifications/cancelled";

/// What smelt says about itself in `initialize`.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "smelt", "title": "smelt", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// Why a request got no result.
#[derive(Debug, Clone)]
pub(crate) enum ClientError {
    /// The server answered with an error.
    Rpc(RpcError),
    /// The connection ended first.
    Closed(String),
    /// The server's answer is not what MCP specifies.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(error) => write!(f, "{error} (code {})", error.code),
            Self::Closed(reason) | Self::Protocol(reason) => f.write_str(reason),
        }
    }
}

type Reply = Result<Value, ClientError>;

/// One connection to an MCP server. Requests go through its [`Peer`], which
/// any number of tasks may use at once. Dropping the client ends the
/// connection.
pub(crate) struct McpClient {
    peer: Peer,
    tasks: Vec<JoinHandle<()>>,
}

impl McpClient {
    /// Speaks MCP over `reader` and `writer`, the server's output and input.
    pub(crate) fn start<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, queued) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(Ok(Waiting::default())),
            outgoing,
        });
        let reader = FrameReader::agent(PEER_NAME, BufReader::new(reader));
        // No write deadline: a server busy with one call may read the next
        // late, and only the writer task waits for it.
        let writer = FrameWriter::new(PEER_NAME, writer);
        Self {
            tasks: vec![
                tokio::spawn(read_messages(reader, Arc::clone(&shared))),
                tokio::spawn(write_messages(writer, queued, Arc::clone(&shared))),
            ],
            peer: Peer { shared },
        }
    }

    /// Speaks MCP with a server over Streamable HTTP.
    pub(crate) fn start_http(server: Arc<HttpServer>) -> Self {
        let (outgoing, queued) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(Ok(Waiting::default())),
            outgoing,
        });
        Self {
            tasks: vec![tokio::spawn(post_messages(
                server,
                queued,
                Arc::clone(&shared),
            ))],
            peer: Peer { shared },
        }
    }

    pub(crate) fn peer(&self) -> &Peer {
        &self.peer
    }

    /// Ends the connection and waits until its tasks have stopped: requests
    /// still waiting fail, and the server reads end of input.
    pub(crate) async fn close(mut self) {
        self.peer.shared.end(CLOSED.into());
        for task in std::mem::take(&mut self.tasks) {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.peer.shared.end(CLOSED.into());
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A handle that sends requests over a connection.
#[derive(Clone)]
pub(crate) struct Peer {
    shared: Arc<Shared>,
}

impl Peer {
    /// The `initialize` handshake. Once the server answers, sends
    /// `notifications/initialized`. An unknown protocol version is logged,
    /// not refused.
    pub(crate) async fn initialize(&self) -> Result<InitializeResult, ClientError> {
        // The spec forbids cancelling `initialize`.
        let result = self
            .send_request(INITIALIZE, initialize_params(), false)
            .await?;
        let result: InitializeResult = decode("initialize", result)?;
        if !KNOWN_PROTOCOL_VERSIONS.contains(&result.protocol_version.as_str()) {
            protocol::log::entry(
                protocol::log::Level::Warn,
                "mcp_unknown_protocol_version",
                &json!({"version": &result.protocol_version}),
            );
        }
        self.shared
            .send(jsonrpc::notification(INITIALIZED, Value::Null));
        Ok(result)
    }

    /// Every tool the server offers, across all pages of `tools/list`.
    pub(crate) async fn list_tools(&self) -> Result<Vec<Tool>, ClientError> {
        let mut tools = Vec::new();
        let mut cursor = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = match cursor.take() {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let page: ListToolsResult =
                decode("tools/list", self.request("tools/list", params).await?)?;
            tools.extend(page.tools);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(tools),
            }
        }
        Err(ClientError::Protocol(format!(
            "tools/list did not finish within {MAX_TOOL_PAGES} pages"
        )))
    }

    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, ClientError> {
        let mut params = json!({ "name": name });
        if let Some(arguments) = arguments {
            params["arguments"] = Value::Object(arguments);
        }
        decode("tools/call", self.request("tools/call", params).await?)
    }

    /// Request `method`. Dropping the future before the answer tells the
    /// server to stop working on it.
    async fn request(&self, method: &str, params: Value) -> Reply {
        self.send_request(method, params, true).await
    }

    async fn send_request(&self, method: &str, params: Value, cancellable: bool) -> Reply {
        let (id, answer) = self.shared.register()?;
        let mut abandon = Abandon {
            shared: &self.shared,
            id: cancellable.then_some(id),
        };
        self.shared.send(jsonrpc::request(id, method, params));
        let reply = answer
            .await
            .unwrap_or_else(|_| Err(ClientError::Closed(CLOSED.into())));
        abandon.id = None;
        reply
    }
}

/// Cancels request `id` unless it was answered: a caller that stops waiting
/// drops the future that owns this.
struct Abandon<'a> {
    shared: &'a Shared,
    id: Option<u64>,
}

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        if self.shared.forget(id) {
            self.shared.send(jsonrpc::notification(
                CANCELLED,
                json!({"requestId": id, "reason": "smelt stopped waiting for the result"}),
            ));
        }
    }
}

struct Shared {
    /// `Err` with the reason once the connection ended.
    state: Mutex<Result<Waiting, String>>,
    outgoing: mpsc::UnboundedSender<Value>,
}

/// The requests waiting for an answer.
#[derive(Default)]
struct Waiting {
    next_id: u64,
    answers: HashMap<u64, oneshot::Sender<Reply>>,
}

impl Shared {
    fn state(&self) -> std::sync::MutexGuard<'_, Result<Waiting, String>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// A new request id, and where its answer arrives.
    fn register(&self) -> Result<(u64, oneshot::Receiver<Reply>), ClientError> {
        let mut state = self.state();
        let waiting = state
            .as_mut()
            .map_err(|reason| ClientError::Closed(reason.clone()))?;
        let id = waiting.next_id;
        waiting.next_id += 1;
        let (sender, answer) = oneshot::channel();
        waiting.answers.insert(id, sender);
        Ok((id, answer))
    }

    /// Stops waiting for request `id`. Returns whether it was still unanswered.
    fn forget(&self, id: u64) -> bool {
        self.state()
            .as_mut()
            .is_ok_and(|waiting| waiting.answers.remove(&id).is_some())
    }

    fn answer(&self, id: u64, reply: Reply) {
        let sender = self
            .state()
            .as_mut()
            .ok()
            .and_then(|waiting| waiting.answers.remove(&id));
        if let Some(sender) = sender {
            let _ = sender.send(reply);
        }
    }

    /// Queues `message` for the server. Once the writer has stopped, the
    /// connection has ended and every request has failed, so nothing waits on it.
    fn send(&self, message: Value) {
        let _ = self.outgoing.send(message);
    }

    /// Ends the connection for `reason`, failing every request still waiting.
    fn end(&self, reason: String) {
        let ended = std::mem::replace(&mut *self.state(), Err(reason.clone()));
        if let Ok(waiting) = ended {
            for sender in waiting.answers.into_values() {
                let _ = sender.send(Err(ClientError::Closed(reason.clone())));
            }
        }
    }

    fn receive(&self, frame: Value) {
        match jsonrpc::parse(frame) {
            Some(Incoming::Response { id, result }) => {
                self.answer(id, result.map_err(ClientError::Rpc));
            }
            Some(Incoming::Request { id, method, .. }) => {
                let result = match method.as_str() {
                    "ping" => Ok(json!({})),
                    _ => Err(RpcError::method_not_found(format!(
                        "smelt does not handle {method}"
                    ))),
                };
                self.send(jsonrpc::response(&id, result));
            }
            // Progress, logging and list changes need nothing from smelt.
            Some(Incoming::Notification { .. } | Incoming::Invalid) | None => {}
        }
    }
}

async fn read_messages<R>(mut reader: FrameReader<BufReader<R>>, shared: Arc<Shared>)
where
    R: AsyncRead + Unpin,
{
    let reason = loop {
        match reader.read().await {
            Ok(Some(Frame::Json(frame))) => shared.receive(frame),
            // A line that is not JSON answers nothing; keep reading.
            Ok(Some(Frame::Malformed)) => {}
            Ok(None) => break "the server closed the connection".to_owned(),
            Err(error) => break error,
        }
    };
    shared.end(reason);
}

async fn write_messages<W>(
    mut writer: FrameWriter<W>,
    mut queued: mpsc::UnboundedReceiver<Value>,
    shared: Arc<Shared>,
) where
    W: AsyncWrite + Unpin,
{
    while let Some(message) = queued.recv().await {
        if let Err(error) = writer.write(&message).await {
            shared.end(error);
            return;
        }
    }
}

/// Posts each message on its own, so a slow call holds up no other. A failed
/// post fails only its request: the next one may reach the server again.
async fn post_messages(
    server: Arc<HttpServer>,
    mut queued: mpsc::UnboundedReceiver<Value>,
    shared: Arc<Shared>,
) {
    let mut posts = JoinSet::new();
    let mut requests: HashMap<u64, AbortHandle> = HashMap::new();
    loop {
        let message = tokio::select! {
            message = queued.recv() => match message {
                Some(message) => message,
                None => return,
            },
            Some(_) = posts.join_next() => {
                requests.retain(|_, post| !post.is_finished());
                continue;
            }
        };
        let method = message["method"].as_str();
        if method == Some(INITIALIZED) {
            // The server takes no request before this one has arrived.
            server.notify(&message).await;
            continue;
        }
        if method == Some(CANCELLED) {
            let request = message["params"]["requestId"].as_u64();
            if let Some(post) = request.and_then(|id| requests.remove(&id)) {
                post.abort();
            }
        }
        let request = method.and(message["id"].as_u64());
        let (server, shared) = (Arc::clone(&server), Arc::clone(&shared));
        let post = posts.spawn(async move {
            let Some(id) = request else {
                server.notify(&message).await;
                return;
            };
            let reason = match server
                .request(&message, |frame| shared.receive(frame))
                .await
            {
                Ok(()) => return,
                Err(reason) => reason,
            };
            shared.answer(id, Err(ClientError::Closed(reason)));
        });
        if let Some(id) = request {
            requests.insert(id, post);
        }
    }
}

fn decode<T: DeserializeOwned>(method: &str, result: Value) -> Result<T, ClientError> {
    serde_json::from_value(result)
        .map_err(|error| ClientError::Protocol(format!("invalid {method} result: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ContentBlock;
    use std::time::Duration;
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

    /// The server side of an in-memory connection.
    struct FakeServer {
        reader: FrameReader<BufReader<ReadHalf<DuplexStream>>>,
        writer: FrameWriter<WriteHalf<DuplexStream>>,
    }

    impl FakeServer {
        async fn recv(&mut self) -> Value {
            let frame =
                tokio::time::timeout(smelt_test_support::wait::WATCHDOG, self.reader.read())
                    .await
                    .expect("client message in time")
                    .expect("readable connection");
            match frame {
                Some(Frame::Json(message)) => message,
                other => panic!("expected a JSON message, got {other:?}"),
            }
        }

        async fn send(&mut self, message: Value) {
            self.writer.write(&message).await.unwrap();
        }

        async fn reply(&mut self, request: &Value, result: Value) {
            self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                .await;
        }

        async fn handshake(&mut self) {
            let initialize = self.recv().await;
            self.reply(
                &initialize,
                json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "fake", "version": "1"}}),
            )
            .await;
            assert_eq!(self.recv().await["method"], "notifications/initialized");
        }
    }

    fn connect() -> (McpClient, FakeServer) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        let server = FakeServer {
            reader: FrameReader::new("client", BufReader::new(server_read)),
            writer: FrameWriter::new("client", server_write),
        };
        (McpClient::start(client_read, client_write), server)
    }

    #[tokio::test]
    async fn handshake_offers_smelt_and_announces_initialized() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let handshake = tokio::spawn(async move { peer.initialize().await });

        let initialize = server.recv().await;
        assert_eq!(initialize["method"], "initialize");
        assert_eq!(initialize["params"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(initialize["params"]["capabilities"], json!({}));
        assert_eq!(initialize["params"]["clientInfo"]["name"], "smelt");
        // A server may ping before the handshake completes.
        server
            .send(json!({"jsonrpc": "2.0", "id": "early", "method": "ping"}))
            .await;
        assert_eq!(
            server.recv().await,
            json!({"jsonrpc": "2.0", "id": "early", "result": {}})
        );
        server
            .reply(
                &initialize,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake", "version": "1.2"},
                    "instructions": "use wisely",
                    "futureField": true,
                }),
            )
            .await;

        assert_eq!(
            server.recv().await,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        );
        let info = handshake.await.unwrap().unwrap();
        let server_info = info.server_info.unwrap();
        assert_eq!(
            (server_info.name.as_str(), server_info.version.as_str()),
            ("fake", "1.2")
        );
        assert_eq!(info.instructions.as_deref(), Some("use wisely"));
    }

    #[tokio::test]
    async fn handshake_accepts_an_unknown_protocol_version() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let handshake = tokio::spawn(async move { peer.initialize().await });
        let initialize = server.recv().await;
        server
            .reply(&initialize, json!({"protocolVersion": "2099-01-01"}))
            .await;

        let result = handshake.await.unwrap().unwrap();
        assert_eq!(result.protocol_version, "2099-01-01");
        assert_eq!(server.recv().await["method"], "notifications/initialized");
    }

    #[tokio::test]
    async fn list_tools_follows_cursors_across_pages() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let listing = tokio::spawn(async move { peer.list_tools().await });

        let first = server.recv().await;
        assert_eq!(first["method"], "tools/list");
        assert_eq!(first["params"], json!({}));
        server
            .reply(
                &first,
                json!({"tools": [{"name": "read", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}], "nextCursor": "page-2"}),
            )
            .await;
        let second = server.recv().await;
        assert_eq!(second["params"], json!({"cursor": "page-2"}));
        server
            .reply(
                &second,
                json!({"tools": [{"name": "write", "description": "Writes", "inputSchema": {"type": "object"}}]}),
            )
            .await;

        let tools = listing.await.unwrap().unwrap();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["read", "write"]);
        assert_eq!(
            tools[0].annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        assert_eq!(tools[1].description.as_deref(), Some("Writes"));
    }

    #[tokio::test]
    async fn server_requests_during_a_call_are_answered() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let call = tokio::spawn(async move {
            peer.call_tool(
                "echo",
                Some(json!({"text": "hi"}).as_object().unwrap().clone()),
            )
            .await
        });

        let request = server.recv().await;
        assert_eq!(request["method"], "tools/call");
        assert_eq!(
            request["params"],
            json!({"name": "echo", "arguments": {"text": "hi"}})
        );
        server
            .send(json!({"jsonrpc": "2.0", "id": 90, "method": "ping"}))
            .await;
        assert_eq!(
            server.recv().await,
            json!({"jsonrpc": "2.0", "id": 90, "result": {}})
        );
        server
            .send(json!({"jsonrpc": "2.0", "id": 91, "method": "sampling/createMessage", "params": {}}))
            .await;
        assert_eq!(
            server.recv().await["error"]["code"],
            RpcError::METHOD_NOT_FOUND
        );
        server
            .send(json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}}))
            .await;
        server
            .reply(
                &request,
                json!({"content": [{"type": "text", "text": "hi"}, {"type": "hologram"}], "isError": false}),
            )
            .await;

        let result = call.await.unwrap().unwrap();
        assert!(matches!(
            result.content.as_slice(),
            [ContentBlock::Text { text }, ContentBlock::Unknown] if text == "hi"
        ));
        assert_eq!(result.is_error, Some(false));
    }

    #[tokio::test]
    async fn error_responses_fail_only_their_request() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let failing = tokio::spawn({
            let peer = peer.clone();
            async move { peer.call_tool("missing", None).await }
        });
        let failed = server.recv().await;
        assert_eq!(failed["params"], json!({"name": "missing"}));
        let working = tokio::spawn(async move { peer.call_tool("present", None).await });
        let worked = server.recv().await;

        server.reply(&worked, json!({})).await;
        server
            .send(json!({"jsonrpc": "2.0", "id": failed["id"], "error": {"code": -32602, "message": "Unknown tool"}}))
            .await;

        assert!(working.await.unwrap().unwrap().content.is_empty());
        let error = failing.await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "Unknown tool (code -32602)");
    }

    #[tokio::test]
    async fn abandoned_request_is_cancelled() {
        let (client, mut server) = connect();
        let peer = client.peer();
        let call = peer.call_tool("slow", None);
        assert!(tokio::time::timeout(Duration::from_millis(20), call)
            .await
            .is_err());

        let request = server.recv().await;
        let cancelled = server.recv().await;
        assert_eq!(cancelled["method"], "notifications/cancelled");
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
    }

    #[tokio::test]
    async fn requests_fail_when_the_server_goes_away() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let call = tokio::spawn(async move { peer.call_tool("echo", None).await });
        server.recv().await;
        drop(server);

        let error = call.await.unwrap().unwrap_err();
        assert!(matches!(error, ClientError::Closed(_)), "{error}");
        assert!(matches!(
            client.peer().call_tool("echo", None).await,
            Err(ClientError::Closed(_))
        ));
    }

    #[tokio::test]
    async fn closing_ends_the_servers_input() {
        let (client, mut server) = connect();
        let peer = client.peer().clone();
        let handshake = tokio::spawn(async move { peer.initialize().await });
        server.handshake().await;
        handshake.await.unwrap().unwrap();

        client.close().await;
        assert!(server.reader.read().await.unwrap().is_none());
    }
}
