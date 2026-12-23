use serde_json::{json, Value};
use smelt_sdk::{
    llm::{ChatTransport, ProviderClient},
    Client, ModelErrorKind, ModelTarget,
};
use std::{future::Future, pin::Pin, sync::Arc};

struct Triage;

impl ChatTransport for Triage {
    fn send(
        &self,
        request: reqwest::Request,
    ) -> Pin<Box<dyn Future<Output = Result<reqwest::Response, String>> + Send>> {
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(
            body["messages"],
            json!([{"role":"system","content":"Classify"},{"role":"user","content":"hello"}])
        );
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(body["max_tokens"], 4);
        assert!(body.get("tools").is_none());
        let response = json!({"id":"abc","model":"test","choices":[{"index":0,"message":{"role":"assistant","content":"AGENT"},"finish_reason":"stop"}]});
        Box::pin(async move {
            Ok(http::Response::builder()
                .header("content-type", "application/json")
                .body(reqwest::Body::from(response.to_string()))
                .unwrap()
                .into())
        })
    }
}

#[tokio::test]
async fn one_shot_settings_are_local_and_json_is_checked() {
    let client = Client::from(
        ProviderClient::new(smelt_sdk::llm::http_client()).with_transport(Some(Arc::new(Triage))),
    );
    let model = ModelTarget::new(
        "openai-compatible",
        "http://scripted.invalid",
        "test",
        "test",
    );
    let ask = || {
        client
            .agent(&model)
            .session_id("triage")
            .on_event(|context, _| {
                assert_eq!(context.session_id, "triage");
                assert_eq!(context.turn_id, None);
            })
            .system_prompt("Classify")
            .temperature(0.)
            .max_tokens(4)
            .ask(&[], "hello")
    };
    assert_eq!(ask().text().await.unwrap(), "AGENT");
    assert_eq!(
        ask().json::<Value>().await.unwrap_err().kind,
        ModelErrorKind::InvalidResponse
    );
    assert!(model.config.max_tokens.is_none());
}

#[cfg(feature = "typed-tools")]
#[test]
fn scalar_arguments_are_rejected_at_construction() {
    let tool = smelt_sdk::Tool::new("echo", "Echo", |s: String, _| async move {
        Ok::<_, &'static str>(s)
    });
    assert!(matches!(tool, Err(smelt_sdk::ToolSchemaError)));
}

#[cfg(feature = "typed-tools")]
#[tokio::test]
async fn typed_tools_validate_before_dispatch_and_filter_both_views() {
    use smelt_sdk::{
        kernel::OutputSink, protocol::InvocationId, CombinedTools, Tool, ToolCall, ToolResult,
        Tools,
    };
    #[derive(serde::Deserialize, schemars::JsonSchema, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        send: bool,
    }
    async fn decide(
        decision: Decision,
        _: smelt_sdk::TurnContext,
    ) -> Result<Decision, &'static str> {
        Ok(decision)
    }
    let tools = CombinedTools::new()
        .with(Tool::new("decide", "Choose", decide).unwrap().terminal())
        .with(Tool::new("other", "Other", decide).unwrap().concurrent());
    assert_eq!(
        tools.execution("other"),
        Some(smelt_sdk::ToolExecutionMode::Concurrent)
    );
    let tools = tools.only(&["decide"]);
    assert_eq!(tools.definitions().len(), 1);
    assert!(tools.execution("other").is_none());
    assert!(tools.is_terminal("decide"));
    let schema = &tools.definitions()[0].function.parameters;
    assert_eq!(schema["properties"]["send"]["type"], "boolean");
    assert_eq!(schema["additionalProperties"], false);
    let mut call = ToolCall {
        invocation_id: InvocationId::new(1),
        call_id: "one".into(),
        name: "decide".into(),
        args: Default::default(),
        called_at_ms: 0,
        context: Default::default(),
        output: OutputSink::discard(),
    };
    assert!(matches!(tools.call(&call).await, ToolResult::Output(out) if out.is_error));
    call.args.insert("send".into(), json!(false));
    assert_eq!(
        tools.call(&call).await,
        ToolResult::Json(json!({"send":false}))
    );
}
