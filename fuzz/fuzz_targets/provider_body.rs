#![no_main]

//! Provider body construction fuzzing. This keeps provider wire-format/cache
//! decisions in a low-dependency target instead of relying on the TUI shell to
//! accidentally reach them.

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use protocol::{Content, Message, ModelConfig, ReasoningBlock, ReasoningEffort, Role};
use smelt_fuzz::cache_common::{build_tools, ArbTool};
use smelt_provider::{
    fuzz_api_key_auth, fuzz_build_anthropic_body, fuzz_build_chat_completions_body,
    fuzz_build_openai_body, fuzz_chat_reasoning_origin, fuzz_extract_tool_calls,
    fuzz_parse_catalog, normalize_api_base, CacheConfig, ProviderKind,
};

#[derive(Arbitrary, Debug)]
struct Input {
    system: String,
    texts: Vec<String>,
    tools: Vec<ArbTool>,
    model: String,
    effort: u8,
    cache_key: Option<String>,
    ttl_long: bool,
    provider_type: String,
    api_base: String,
    api_key: String,
    catalog_json: String,
    extract_text: String,
}

struct ExpectedBodySchema<'a> {
    model: &'a str,
    message_count: usize,
    /// Anthropic rejects blank text blocks, so blank messages are left out.
    anthropic_message_count: usize,
    tool_count: usize,
    effort: ReasoningEffort,
    cache_key_chars: Option<usize>,
    replay_field: Option<&'a str>,
    reasoning: &'a str,
    replay_messages: &'a [bool],
}

fn run(input: Input) {
    assert_provider_helpers(&input);
    let expected_message_count = input.texts.len().min(12);
    let expected_anthropic_message_count = input
        .texts
        .iter()
        .take(12)
        .filter(|text| !text.trim().is_empty())
        .count();
    let expected_cache_key_chars = input.cache_key.as_ref().map(|s| s.chars().take(64).count());
    let model = if input.model.is_empty() {
        "fuzz"
    } else {
        &input.model
    };
    let Some(provider) = smelt_provider::BackendKind::from_config(&input.provider_type).http()
    else {
        return;
    };
    let origin = fuzz_chat_reasoning_origin(provider, &input.api_base, model);
    let fields = [
        "reasoning_content",
        "reasoning",
        "reasoning_text",
        "tool_metadata",
    ];
    let field = fields[usize::from(input.effort >> 2) % fields.len()];
    let replay_field = (field != "tool_metadata").then_some(field);
    let mut messages = vec![Message::system(input.system)];
    let mut replay_messages = vec![false];
    for (i, text) in input.texts.into_iter().take(12).enumerate() {
        let mut message = if i % 3 == 2 {
            Message::assistant(Some(Content::text(text)), None, None)
        } else {
            Message::user(Content::text(text))
        };
        let scope = (i / 3 + usize::from(input.effort >> 4)) % 4;
        let source = match scope {
            0 => origin.clone(),
            1 => fuzz_chat_reasoning_origin(
                if provider == ProviderKind::Copilot {
                    ProviderKind::OpenAiCompatible
                } else {
                    ProviderKind::Copilot
                },
                &input.api_base,
                model,
            ),
            2 => fuzz_chat_reasoning_origin(provider, &format!("{}/other", input.api_base), model),
            _ => fuzz_chat_reasoning_origin(provider, &input.api_base, &format!("{model}-other")),
        };
        message.reasoning_content = Some(input.extract_text.clone());
        message.reasoning_details = Some(vec![ReasoningBlock {
            provider: ReasoningBlock::CHAT_COMPLETIONS.into(),
            data: serde_json::json!({"field": field, "origin": source}),
        }]);
        message.tool_metadata = Some(serde_json::json!({"summary": "internal"}));
        message.is_error = true;
        replay_messages
            .push(message.role == Role::Assistant && scope == 0 && replay_field.is_some());
        messages.push(message);
    }
    let tools = build_tools(&input.tools);
    let cfg = ModelConfig::default();
    let effort = match input.effort % 4 {
        0 => ReasoningEffort::Off,
        1 => ReasoningEffort::Low,
        2 => ReasoningEffort::Medium,
        _ => ReasoningEffort::High,
    };
    let cache = CacheConfig {
        anthropic_markers: true,
        ttl_long: input.ttl_long,
        prompt_cache_key: input.cache_key,
    };
    let anthropic =
        fuzz_build_anthropic_body(&messages, &tools, model, effort.clone(), &cfg, &cache);
    let chat = fuzz_build_chat_completions_body(
        &messages,
        &tools,
        model,
        effort.clone(),
        &cfg,
        provider,
        &input.api_base,
    );
    let openai = fuzz_build_openai_body(&messages, &tools, model, effort.clone(), &cfg, &cache);

    let expected = ExpectedBodySchema {
        model,
        message_count: expected_message_count,
        anthropic_message_count: expected_anthropic_message_count,
        tool_count: tools.len(),
        effort,
        cache_key_chars: expected_cache_key_chars,
        replay_field,
        reasoning: &input.extract_text,
        replay_messages: &replay_messages,
    };
    assert_provider_body_schema(&anthropic, &chat, &openai, &expected);
}

fn assert_provider_body_schema(
    anthropic: &serde_json::Value,
    chat: &serde_json::Value,
    openai: &serde_json::Value,
    expected: &ExpectedBodySchema<'_>,
) {
    assert_eq!(
        anthropic["model"], expected.model,
        "anthropic body model changed"
    );
    assert_eq!(
        chat["model"], expected.model,
        "chat completions body model changed"
    );
    assert_eq!(openai["model"], expected.model, "openai body model changed");

    let anthropic_messages = anthropic["messages"]
        .as_array()
        .expect("anthropic messages is an array");
    assert_eq!(
        anthropic_messages.len(),
        expected.anthropic_message_count,
        "anthropic message count changed"
    );
    for message in anthropic_messages {
        assert!(
            matches!(message["role"].as_str(), Some("user" | "assistant")),
            "anthropic message has invalid role: {message:?}"
        );
        assert!(
            message["content"].is_array(),
            "anthropic message content is not an array"
        );
    }

    let chat_messages = chat["messages"]
        .as_array()
        .expect("chat messages is an array");
    assert_eq!(
        chat_messages.len(),
        expected.message_count + 1,
        "chat completions message count changed"
    );
    for (index, message) in chat_messages.iter().enumerate() {
        assert!(
            matches!(
                message["role"].as_str(),
                Some("system" | "user" | "assistant" | "tool")
            ),
            "chat completions message has invalid role: {message:?}"
        );
        let allowed = match message["role"].as_str() {
            Some("assistant") => &["role", "content", "tool_calls"][..],
            Some("tool") => &["role", "content", "tool_call_id"][..],
            _ => &["role", "content"][..],
        };
        assert!(
            message.as_object().is_some_and(|object| object
                .keys()
                .all(|key| allowed.contains(&key.as_str())
                    || (expected.replay_messages[index]
                        && expected.replay_field == Some(key.as_str())))),
            "chat completions message leaked internal fields: {message:?}"
        );
        for field in ["reasoning_content", "reasoning", "reasoning_text"] {
            let value = message.get(field);
            if expected.replay_messages[index] && expected.replay_field == Some(field) {
                assert_eq!(
                    value.and_then(serde_json::Value::as_str),
                    Some(expected.reasoning),
                    "same-origin reasoning was changed or lost"
                );
            } else {
                assert!(value.is_none(), "incompatible reasoning was replayed");
            }
        }
    }

    let openai_input = openai["input"]
        .as_array()
        .expect("openai input is an array");
    assert_eq!(
        openai_input.len(),
        expected.message_count,
        "openai input count changed"
    );
    for item in openai_input {
        let item_type = item["type"].as_str();
        let role = item["role"].as_str();
        assert!(
            role.is_some()
                || matches!(
                    item_type,
                    Some("function_call" | "function_call_output" | "reasoning")
                ),
            "openai input item lost role/type identity: {item:?}"
        );
    }

    assert_tool_array(anthropic.get("tools"), expected.tool_count, "anthropic");
    assert_chat_tool_array(chat.get("tools"), expected.tool_count);
    assert_tool_array(openai.get("tools"), expected.tool_count, "openai");

    assert!(
        count_cache_controls(anthropic) <= 4,
        "anthropic body has more than four cache_control markers: {anthropic:?}"
    );
    assert!(
        anthropic.get("prompt_cache_key").is_none(),
        "anthropic body leaked OpenAI prompt_cache_key"
    );
    match expected.cache_key_chars {
        Some(chars) => {
            let key = openai["prompt_cache_key"]
                .as_str()
                .expect("openai body missing prompt_cache_key");
            assert_eq!(
                key.chars().count(),
                chars,
                "openai prompt_cache_key clamp length changed"
            );
        }
        None => assert!(
            openai.get("prompt_cache_key").is_none(),
            "openai body unexpectedly set prompt_cache_key"
        ),
    }

    if expected.effort == ReasoningEffort::Off {
        assert!(
            chat.get("reasoning_effort").is_none(),
            "chat completions body set reasoning while effort is off"
        );
        assert!(
            openai.get("reasoning").is_none(),
            "openai body set reasoning while effort is off"
        );
    } else {
        assert_eq!(
            chat["reasoning_effort"],
            expected.effort.label(),
            "chat completions reasoning effort changed"
        );
        assert!(
            openai.get("reasoning").is_some(),
            "openai body omitted reasoning while effort is enabled"
        );
    }
}

fn assert_tool_array(
    value: Option<&serde_json::Value>,
    expected_tool_count: usize,
    provider: &str,
) {
    if expected_tool_count == 0 {
        assert!(value.is_none(), "{provider} body emitted empty tools array");
        return;
    }
    let tools = value
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("{provider} tools is not an array"));
    assert_eq!(
        tools.len(),
        expected_tool_count,
        "{provider} tool count changed"
    );
    let mut names = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool["name"]
            .as_str()
            .unwrap_or_else(|| panic!("{provider} tool without name: {tool:?}"));
        assert!(!name.is_empty(), "{provider} tool has empty name");
        names.push(name);
    }
    assert!(
        names.windows(2).all(|pair| pair[0] <= pair[1]),
        "{provider} tools are not sorted by name: {names:?}"
    );
}

fn assert_chat_tool_array(value: Option<&serde_json::Value>, expected: usize) {
    if expected == 0 {
        assert!(
            value.is_none(),
            "chat completions body emitted empty tools array"
        );
        return;
    }
    let tools = value
        .and_then(serde_json::Value::as_array)
        .expect("chat completions tools is an array");
    assert_eq!(tools.len(), expected, "chat completions tool count changed");
    for tool in tools {
        assert_eq!(tool["type"], "function");
        assert!(
            tool["function"]["name"]
                .as_str()
                .is_some_and(|name| !name.is_empty()),
            "chat completions tool has no function name: {tool:?}"
        );
    }
}

fn assert_provider_helpers(input: &Input) {
    let normalized = normalize_api_base(&input.api_base);
    assert_eq!(
        normalize_api_base(&normalized),
        normalized,
        "API base normalization is not idempotent"
    );

    let configured =
        smelt_provider::BackendKind::from_config_and_url(&input.provider_type, &input.api_base);
    let normalized_kind =
        smelt_provider::BackendKind::from_config_and_url(&input.provider_type, &normalized);
    assert_eq!(
        configured, normalized_kind,
        "API normalization changed provider routing"
    );
    if let Some(configured) = configured.http() {
        let auth = fuzz_api_key_auth(configured, &input.api_key);
        if input.api_key.is_empty() {
            assert!(auth.is_none(), "empty API key produced auth configuration");
        } else {
            assert_eq!(
                auth,
                configured.descriptor().api_key_auth,
                "API key auth diverged from provider descriptor"
            );
        }
    }

    let _ = fuzz_parse_catalog(&input.catalog_json);
    let (_calls, cleaned) = fuzz_extract_tool_calls(&input.extract_text);
    if let Some(cleaned) = cleaned {
        let (remaining_calls, cleaned_again) = fuzz_extract_tool_calls(&cleaned);
        assert_eq!(
            remaining_calls, 0,
            "cleaned provider text still contains tool calls"
        );
        assert_eq!(cleaned_again.as_deref(), Some(cleaned.as_str()));
    }
}

fn count_cache_controls(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(count_cache_controls).sum::<usize>()
        }
        serde_json::Value::Array(values) => values.iter().map(count_cache_controls).sum(),
        _ => 0,
    }
}

fuzz_target!(|input: Input| run(input));
