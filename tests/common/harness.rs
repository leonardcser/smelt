//! Subprocess + wiremock harness for integration scenarios.

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub struct Harness {
    pub mock: MockServer,
    pub config_dir: TempDir,
}

impl Harness {
    /// Stand up a wiremock server and a tempdir that will become
    /// `XDG_CONFIG_HOME`. Caller mounts response stubs on
    /// `harness.mock` before driving.
    pub async fn new() -> Self {
        let mock = MockServer::start().await;
        let config_dir = tempfile::tempdir().expect("tempdir");
        Self { mock, config_dir }
    }

    /// Write an `init.lua` that registers a provider routing all traffic
    /// through the wiremock server. `provider_type` is one of `anthropic` /
    /// `openai` / `openai-compatible` / etc.
    pub fn write_config(&self, provider_type: &str, model: &str) {
        let smelt_dir = self.smelt_dir();
        std::fs::create_dir_all(&smelt_dir).expect("mkdir");
        let lua = format!(
            "smelt.provider.register(\"test\", {{\n  type = \"{provider_type}\",\n  api_base = \"{api_base}\",\n  api_key_env = \"SMELT_TEST_API_KEY\",\n  models = {{ \"{model}\" }},\n}})\n",
            api_base = self.mock.uri(),
        );
        std::fs::write(smelt_dir.join("init.lua"), lua).expect("write init.lua");
    }

    /// Append `src` to `init.lua` in the tempdir. Pass empty string for no
    /// additional configuration.
    pub fn write_init_lua(&self, src: &str) {
        let smelt_dir = self.smelt_dir();
        std::fs::create_dir_all(&smelt_dir).expect("mkdir");
        let path = smelt_dir.join("init.lua");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open init.lua");
        use std::io::Write;
        file.write_all(src.as_bytes()).expect("append init.lua");
    }

    /// Mount a `POST /messages` stub returning a canned Anthropic SSE
    /// stream. Each entry is one SSE event (the JSON object that goes
    /// after `data: `). The stub is registered for the lifetime of the
    /// `Harness`.
    pub async fn mount_anthropic_sse(&self, events: &[Value]) {
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body(events)),
            )
            .mount(&self.mock)
            .await;
    }

    /// Mount a `POST /messages` stub that answers one request with a canned
    /// Anthropic SSE stream. Stubs mounted this way answer requests in the
    /// order they were mounted, which scripts a multi-step turn.
    pub async fn mount_anthropic_sse_once(&self, events: &[Value]) {
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body(events)),
            )
            .up_to_n_times(1)
            .mount(&self.mock)
            .await;
    }

    /// Mount a `POST /messages` stub returning an HTTP error with a
    /// JSON error body. Useful for pinning the error path (401, 429,
    /// 500, etc.).
    pub async fn mount_http_error(&self, status: u16, body: Value) {
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("content-type", "application/json")
                    .set_body_json(body),
            )
            .mount(&self.mock)
            .await;
    }

    /// Run `smelt --headless --format=json -p <message>` and return the
    /// parsed JSONL events from stdout. Stderr is discarded. Events are
    /// returned as `serde_json::Value` so snapshots own the structural
    /// shape.
    pub fn run(&self, message: &str, model_ref: &str) -> RunOutput {
        self.run_with_args(&["--no-tool-calling"], message, model_ref)
    }

    /// Like [`Harness::run`], with tools on and in yolo mode, so the model's
    /// tool calls run without approval.
    pub fn run_with_tools(&self, message: &str, model_ref: &str) -> RunOutput {
        self.run_with_args(&["--mode", "yolo"], message, model_ref)
    }

    fn run_with_args(&self, args: &[&str], message: &str, model_ref: &str) -> RunOutput {
        let bin = env!("CARGO_BIN_EXE_smelt");
        let out = Command::new(bin)
            .args(["--headless", "--format", "json"])
            .args(args)
            .args(["-m", model_ref])
            .arg(message)
            .env("XDG_CONFIG_HOME", self.config_dir.path())
            .env("SMELT_TEST_API_KEY", "stub-key")
            .env("NO_COLOR", "1")
            .current_dir("/")
            .output()
            .expect("smelt failed to launch");
        RunOutput {
            events: parse_jsonl(&out.stdout),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            status: out.status.code().unwrap_or(-1),
        }
    }

    fn smelt_dir(&self) -> PathBuf {
        self.config_dir.path().join("smelt")
    }

    /// Drain captured `POST /messages` request bodies the wiremock saw
    /// during this run. Bodies are parsed as JSON; entries that fail to
    /// parse (binary, malformed) are dropped silently. Useful for
    /// asserting on what we *sent* - `cache_control` markers,
    /// `prompt_cache_key`, tool ordering - not just what we received.
    pub async fn captured_request_bodies(&self) -> Vec<Value> {
        self.mock
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .collect()
    }
}

#[allow(dead_code)]
pub struct RunOutput {
    pub events: Vec<Value>,
    pub stderr: String,
    pub status: i32,
}

fn sse_body(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(event).expect("serialize sse event"));
        body.push_str("\n\n");
    }
    body
}

fn parse_jsonl(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(canonical_json)
        .collect()
}

fn canonical_json(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonical_json).collect()),
        Value::Object(map) => {
            let mut entries = map.into_iter().collect::<Vec<_>>();
            entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, canonical_json(value)))
                    .collect(),
            )
        }
        Value::String(text) => Value::String(canonical_json_suffix(&text).unwrap_or(text)),
        value => value,
    }
}

fn canonical_json_suffix(text: &str) -> Option<String> {
    let (prefix, json) = text.rsplit_once(": ")?;
    let value = serde_json::from_str::<Value>(json).ok()?;
    let canonical = serde_json::to_string(&canonical_json(value)).ok()?;
    Some(format!("{prefix}: {canonical}"))
}
