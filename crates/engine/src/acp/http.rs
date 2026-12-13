//! smelt's MCP server for an ACP agent, over streamable HTTP on loopback.
//! Each message goes to the session runtime, which answers it; a bearer
//! token keeps other local processes out.

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::convert::Infallible;
use tokio::sync::{mpsc, oneshot};

/// Largest request body the server reads.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// One JSON-RPC message from the agent, and where its response goes.
pub(super) struct Message {
    pub message: Value,
    /// Takes the response, or `None` for a notification.
    pub reply: oneshot::Sender<Option<Value>>,
}

pub(super) struct Server {
    pub url: String,
    pub token: String,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    /// Listens on a free loopback port. Messages arrive on the receiver.
    pub(super) async fn start() -> Result<(Self, mpsc::Receiver<Message>), String> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("could not start smelt's MCP server: {e}"))?;
        let address = listener
            .local_addr()
            .map_err(|e| format!("could not start smelt's MCP server: {e}"))?;
        let token = smelt_text::hex_lower(&smelt_llm::random_bytes::<16>());
        let (tx, rx) = mpsc::channel(64);
        let expected = format!("Bearer {token}");
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let tx = tx.clone();
                let expected = expected.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        handle(request, tx.clone(), expected.clone())
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Ok((
            Self {
                url: format!("http://{address}/mcp"),
                token,
                task,
            },
            rx,
        ))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn respond(status: StatusCode, body: Option<Value>) -> Response<Full<Bytes>> {
    let mut response = Response::builder().status(status);
    let body = match body {
        Some(body) => {
            response = response.header("content-type", "application/json");
            Bytes::from(body.to_string())
        }
        None => Bytes::new(),
    };
    response
        .body(Full::new(body))
        .expect("response parts are valid")
}

async fn handle(
    request: Request<Incoming>,
    tx: mpsc::Sender<Message>,
    expected: String,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let authorized = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == expected);
    if !authorized {
        return Ok(respond(StatusCode::UNAUTHORIZED, None));
    }
    match (request.method(), request.uri().path()) {
        (&hyper::Method::POST, "/mcp") => {}
        // No server-initiated stream, and sessions end with the agent.
        (_, "/mcp") => return Ok(respond(StatusCode::METHOD_NOT_ALLOWED, None)),
        _ => return Ok(respond(StatusCode::NOT_FOUND, None)),
    }
    let body = match http_body_util::Limited::new(request.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(body) => body.to_bytes(),
        Err(_) => return Ok(respond(StatusCode::PAYLOAD_TOO_LARGE, None)),
    };
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return Ok(respond(StatusCode::BAD_REQUEST, None));
    };
    let (reply, response) = oneshot::channel();
    if tx.send(Message { message, reply }).await.is_err() {
        return Ok(respond(StatusCode::SERVICE_UNAVAILABLE, None));
    }
    Ok(match response.await {
        Ok(Some(response)) => respond(StatusCode::OK, Some(response)),
        Ok(None) => respond(StatusCode::ACCEPTED, None),
        Err(_) => respond(StatusCode::SERVICE_UNAVAILABLE, None),
    })
}
