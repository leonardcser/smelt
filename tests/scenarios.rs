//! Integration scenarios driving the `smelt` binary against a wiremock'd
//! provider. Each `#[tokio::test]` is one flow: prompt + canned LLM
//! response → assertions on the JSONL event stream.

mod common;

use common::harness::Harness;

/// Shell escapes bypass the model and preserve the child command's status.
#[tokio::test]
async fn shell_escape_propagates_child_status() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");
    h.write_init_lua("");

    let out = h.run("!exit 7", "test/claude-test");

    assert_eq!(out.status, 7, "stderr: {}", out.stderr);
    assert!(out.events.is_empty(), "{:?}", out.events);
}

#[tokio::test]
async fn headless_skips_syntax_warmup() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_smelt"))
        .args(["--headless", "--bench", "-m", "test/claude-test", "!exit 0"])
        .env("XDG_CONFIG_HOME", h.config_dir.path())
        .env("XDG_DATA_HOME", h.config_dir.path())
        .env("XDG_STATE_HOME", h.config_dir.path())
        .env("XDG_CACHE_HOME", h.config_dir.path())
        .env("SMELT_TEST_API_KEY", "stub-key")
        .current_dir(h.config_dir.path())
        .output()
        .expect("launch headless smelt");

    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    let trace = String::from_utf8(out.stdout).expect("UTF-8 startup trace");
    assert!(trace.contains("startup:services"), "{trace}");
    assert!(
        !trace.contains("startup:syntax_warmup_scheduled"),
        "{trace}"
    );
    assert!(!trace.contains("warmup:syntect"), "{trace}");
}

#[cfg(unix)]
#[tokio::test]
async fn headless_names_a_deleted_working_directory() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");
    let parent = std::fs::canonicalize(h.config_dir.path()).unwrap();
    let gone = parent.join("gone");
    std::fs::create_dir(&gone).unwrap();

    let out = std::process::Command::new("sh")
        .args(["-c", r#"rmdir "$PWD" && exec "$0" "$@""#])
        .arg(env!("CARGO_BIN_EXE_smelt"))
        .args(["--headless", "-m", "test/claude-test", "hi"])
        .env("XDG_CONFIG_HOME", &parent)
        .env("XDG_DATA_HOME", &parent)
        .env("XDG_STATE_HOME", &parent)
        .env("XDG_CACHE_HOME", &parent)
        .env("SMELT_TEST_API_KEY", "stub-key")
        .current_dir(&gone)
        .output()
        .expect("launch headless smelt");

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "working directory unavailable: {}; run smelt in {}",
            gone.display(),
            parent.display()
        )),
        "{stderr}"
    );
    let requests = h.mock.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .all(|request| request.method.as_str() == "GET"));
}

/// Plain turn: user types a prompt; provider returns a single text
/// content block; engine emits the streaming + completion events.
#[tokio::test]
async fn plain_turn() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");
    h.write_init_lua("");
    h.mount_anthropic_sse(&[
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_test",
                "type": "message",
                "role": "assistant",
                "model": "claude-test",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 10, "output_tokens": 0 }
            }
        }),
        serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        }),
        serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "hello" }
        }),
        serde_json::json!({
            "type": "content_block_stop",
            "index": 0
        }),
        serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null },
            "usage": { "output_tokens": 1 }
        }),
        serde_json::json!({ "type": "message_stop" }),
    ])
    .await;

    let out = h.run("hi", "test/claude-test");
    assert_eq!(out.status, 0, "stderr: {}", out.stderr);
    insta::assert_json_snapshot!(out.events, {
        "[].Session.id" => "[session_id]",
        "[].HistoryUpdated.update.items[].sent_at_ms" => "[sent_at_ms]",
        "[].TurnComplete.meta.elapsed_ms" => "[elapsed_ms]",
        "[].TurnComplete.meta.avg_tps" => "[avg_tps]",
        "[].TokenUsage.tokens_per_sec" => "[tps]",
    });
}

/// Provider returns 401 Unauthorized. The engine emits `TurnError`, and the
/// headless process reports a dispatch failure.
#[tokio::test]
async fn provider_auth_error() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");
    h.write_init_lua("");
    h.mount_http_error(
        401,
        serde_json::json!({
            "error": { "type": "authentication_error", "message": "invalid api key" }
        }),
    )
    .await;

    let out = h.run("hi", "test/claude-test");
    assert_eq!(out.status, 3, "stderr: {}", out.stderr);
    insta::assert_json_snapshot!(out.events, {
        "[].Session.id" => "[session_id]",
        "[].HistoryUpdated.update.items[].sent_at_ms" => "[sent_at_ms]",
        "[].TurnComplete.meta.elapsed_ms" => "[elapsed_ms]",
        "[].TurnComplete.meta.avg_tps" => "[avg_tps]",
        "[].TokenUsage.tokens_per_sec" => "[tps]",
    });
}

/// Incomplete stream: provider sends a `text_delta` then closes the
/// connection without `content_block_stop` / `message_delta` /
/// `message_stop`. Engine detects the premature EOF and emits a
/// `TurnError` instead of a silent `TurnComplete`.
#[tokio::test]
async fn incomplete_stream() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");
    h.write_init_lua("");
    h.mount_anthropic_sse(&[
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_test",
                "type": "message",
                "role": "assistant",
                "model": "claude-test",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 4, "output_tokens": 0 }
            }
        }),
        serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        }),
        serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "partial" }
        }),
    ])
    .await;

    let out = h.run("hi", "test/claude-test");
    assert_eq!(out.status, 3, "stderr: {}", out.stderr);
    insta::assert_json_snapshot!(out.events, {
        "[].Session.id" => "[session_id]",
        "[].HistoryUpdated.update.items[].sent_at_ms" => "[sent_at_ms]",
        "[].TurnComplete.meta.elapsed_ms" => "[elapsed_ms]",
        "[].TurnComplete.meta.avg_tps" => "[avg_tps]",
        "[].TokenUsage.tokens_per_sec" => "[tps]",
    });
}

/// Thinking + text: provider streams a `thinking_delta` then a
/// `text_delta`. Engine emits a raw reasoning-part lifecycle, then TextDelta,
/// then Messages with the assistant content (thinking is dropped from the
/// persisted message tail when reasoning effort is off).
#[tokio::test]
async fn thinking_then_text() {
    let h = Harness::new().await;
    h.write_config("anthropic", "claude-test");
    h.write_init_lua("");
    h.mount_anthropic_sse(&[
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_test",
                "type": "message",
                "role": "assistant",
                "model": "claude-test",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 5, "output_tokens": 0 }
            }
        }),
        serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "thinking", "thinking": "" }
        }),
        serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "thinking_delta", "thinking": "let me think" }
        }),
        serde_json::json!({
            "type": "content_block_stop",
            "index": 0
        }),
        serde_json::json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "text", "text": "" }
        }),
        serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": { "type": "text_delta", "text": "answer" }
        }),
        serde_json::json!({
            "type": "content_block_stop",
            "index": 1
        }),
        serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null },
            "usage": { "output_tokens": 3 }
        }),
        serde_json::json!({ "type": "message_stop" }),
    ])
    .await;

    let out = h.run("solve it", "test/claude-test");
    insta::assert_json_snapshot!(out.events, {
        "[].Session.id" => "[session_id]",
        "[].HistoryUpdated.update.items[].sent_at_ms" => "[sent_at_ms]",
        "[].TurnComplete.meta.elapsed_ms" => "[elapsed_ms]",
        "[].TurnComplete.meta.avg_tps" => "[avg_tps]",
        "[].TokenUsage.tokens_per_sec" => "[tps]",
    });
}

/// `prompt_cache_key` is gated to `openai` and `codex` provider kinds.
/// Generic `openai-compatible` endpoints (vllm, llama.cpp, etc.) often
/// don't recognize the field - sending it would be telemetry without
/// any caching benefit.
#[tokio::test]
async fn openai_compatible_omits_prompt_cache_key() {
    let h = Harness::new().await;
    h.write_config("openai-compatible", "gpt-test");
    h.write_init_lua("");
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let mut body = String::new();
    for ev in [
        serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "ok" }
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11 }
        }),
    ] {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(&ev).unwrap());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&h.mock)
        .await;

    let _ = h.run("hi", "test/gpt-test");
    let bodies = h.captured_request_bodies().await;
    let body = bodies.first().expect("captured at least one request body");
    assert!(
        body.get("prompt_cache_key").is_none(),
        "smelt must not send prompt_cache_key to the provider"
    );
}

fn anthropic_reply(
    index: u32,
    block: serde_json::Value,
    delta: serde_json::Value,
    stop: &str,
) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": format!("msg_{index}"),
                "type": "message",
                "role": "assistant",
                "model": "claude-test",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 5, "output_tokens": 0 }
            }
        }),
        serde_json::json!({ "type": "content_block_start", "index": 0, "content_block": block }),
        serde_json::json!({ "type": "content_block_delta", "index": 0, "delta": delta }),
        serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop, "stop_sequence": null },
            "usage": { "output_tokens": 3 }
        }),
        serde_json::json!({ "type": "message_stop" }),
    ]
}

/// The tool result content of the request after the model asked headless
/// smelt to read a PNG file, for a model that takes `modalities`.
async fn read_image_result(modalities: &str) -> serde_json::Value {
    let h = Harness::new().await;
    h.write_init_lua(&format!(
        "smelt.provider.register(\"test\", {{ type = \"anthropic\", api_base = \"{}\", api_key_env = \"SMELT_TEST_API_KEY\", models = {{ {{ name = \"claude-test\", input_modalities = {{ {modalities} }} }} }} }})\n",
        h.mock.uri()
    ));
    let image = h.config_dir.path().join("picture.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\npicture").unwrap();
    let arguments = serde_json::json!({ "file_path": image }).to_string();
    h.mount_anthropic_sse_once(&anthropic_reply(
        1,
        serde_json::json!({ "type": "tool_use", "id": "toolu_read", "name": "read_file", "input": {} }),
        serde_json::json!({ "type": "input_json_delta", "partial_json": arguments }),
        "tool_use",
    ))
    .await;
    h.mount_anthropic_sse_once(&anthropic_reply(
        2,
        serde_json::json!({ "type": "text", "text": "" }),
        serde_json::json!({ "type": "text_delta", "text": "seen" }),
        "end_turn",
    ))
    .await;

    let out = h.run_with_tools("look at the picture", "test/claude-test");
    assert_eq!(out.status, 0, "stderr: {}", out.stderr);
    let requests = h.captured_request_bodies().await;
    assert_eq!(requests.len(), 2, "{requests:#?}");
    let messages = requests[1]["messages"].as_array().unwrap();
    messages.last().unwrap()["content"][0]["content"].clone()
}

/// Headless `read_file` sends an image to a model that takes images, and a
/// note in its place to one that does not.
#[tokio::test]
async fn headless_read_file_sends_images_the_model_takes() {
    let content = read_image_result("\"text\", \"image\"").await;
    let blocks = content.as_array().expect("text and image blocks");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    // The base64 of the file's bytes.
    assert_eq!(blocks[1]["source"]["data"], "iVBORw0KGgpwaWN0dXJl");

    let content = read_image_result("\"text\"").await;
    let text = content.as_str().expect("text only");
    assert!(
        text.ends_with("[image attachment omitted: the model does not take image input]"),
        "{text}"
    );
}
