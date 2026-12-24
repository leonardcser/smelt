use super::*;
use smelt_sdk::{
    Budget, BudgetKind, Client, Compaction, CompactionContext, CompactionPrompt, CompactionReason,
    CompactionState, Completion, Hooks, Threshold, ToolResult, TurnError,
};
use std::time::Duration;

struct Decide;
impl Tools for Decide {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition::new(FunctionSchema {
            name: "decide".into(),
            description: "Choose".into(),
            parameters: json!({"type":"object"}),
        })]
    }
    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        (name == "decide").then_some(ToolExecutionMode::Sequential)
    }
    fn is_terminal(&self, name: &str) -> bool {
        name == "decide"
    }
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
        Box::pin(async move {
            match call.args.get("send") {
                Some(Value::Bool(send)) => ToolResult::Json(json!({"private":send})),
                _ => ToolOutcome::error("send must be boolean").into(),
            }
        })
    }
}

#[cfg(feature = "typed-tools")]
#[tokio::test]
async fn tagged_tool_arguments_are_objects_on_both_wires_and_checked_per_variant() {
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    #[derive(Deserialize, Serialize, JsonSchema)]
    struct Story {
        title: String,
        link: Option<String>,
    }
    #[derive(Deserialize, Serialize, JsonSchema)]
    #[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
    enum Decision {
        Skip {
            reason: String,
        },
        Send {
            reason: String,
            message: String,
            #[serde(default)]
            stories: Vec<Story>,
        },
    }
    let tool = smelt_sdk::Tool::new("decide", "Choose", |decision: Decision, _| async move {
        Ok::<_, &'static str>(decision)
    })
    .unwrap()
    .terminal();
    let valid =
        json!({"action":"send", "reason":"urgent", "message":"now", "stories":[{"title":"news"}]});
    let script = Script::new(vec![
        tool_reply("bad", "decide", json!({"action":"send", "reason":"urgent"})),
        tool_reply("ok", "decide", valid),
        error_reply("capture request"),
    ]);
    let client = Client::from(client(&script));
    let out = client
        .agent(&model())
        .tools(tool.clone())
        .turn("choose")
        .run()
        .await;
    assert_eq!(out.tool_result::<Value>().unwrap()["message"], "now");
    let mut openai = model();
    openai.provider_type = "openai-compatible".into();
    client.agent(&openai).tools(tool).turn("choose").run().await;
    let requests = script.requests();
    assert!(request_text(&requests[1]).contains("missing field"));
    let schema = &requests[0]["tools"][0]["input_schema"];
    assert_eq!(schema, &requests[2]["tools"][0]["function"]["parameters"]);
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    for key in ["$schema", "$defs", "oneOf", "anyOf", "allOf"] {
        assert!(schema.get(key).is_none(), "{schema}");
    }
    let fields = &schema["properties"];
    assert_eq!(fields["action"]["enum"], json!(["skip", "send"]));
    assert_eq!(fields["message"]["type"], "string");
    assert_eq!(schema["required"], json!(["action", "reason"]));
    let story = &fields["stories"]["items"];
    assert_eq!(story["required"], json!(["title"]));
    assert!(story["properties"].get("link").is_some());
}

#[cfg(feature = "typed-tools")]
#[tokio::test]
async fn checkin_repairs_text_then_returns_a_private_decision() {
    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct Decision {
        send: bool,
    }
    let script = Script::new(vec![
        text_reply("skip"),
        tool_reply("ok", "checkin", json!({"send": false})),
        tool_reply("next", "checkin", json!({"send": true})),
    ]);
    let checkin = smelt_sdk::Tool::sync("checkin", "Choose", |decision: Decision, _| {
        Ok::<_, &'static str>(decision.send.then_some("notify"))
    })
    .unwrap()
    .terminal();
    let agent = Client::from(client(&script))
        .agent(&model())
        .system_prompt("Choose a decision.")
        .tools(checkin)
        .require_terminal_tool()
        .budget(Budget::new().max_rounds(2));
    let mut activity = Vec::new();
    let out = agent
        .turn("choose")
        .on_event(|event| {
            if let TurnEvent::ToolFinished {
                tool_name, result, ..
            } = event
            {
                activity.push((tool_name.clone(), result.is_error));
            }
        })
        .run()
        .await;
    assert_eq!(out.stats.rounds, 2);
    assert_eq!(out.tool_result::<Option<String>>().unwrap(), None);
    assert_eq!(out.history.len(), 2);
    let requests = script.requests();
    assert_eq!(requests[0]["system"], requests[1]["system"]);
    assert!(!request_text(&requests[0]).contains("checkin"));
    assert!(request_text(&requests[1]).contains("checkin"));
    let next = agent.turn("again").run().await;
    assert_eq!(next.tool_result::<String>().unwrap(), "notify");
    assert_eq!(activity, [("checkin".to_owned(), false)]);
}

#[tokio::test]
async fn required_terminal_tool_respects_limits_and_rejects_missing_tools() {
    let script = Script::new(vec![text_reply("skip"); 4]);
    let client = Client::from(client(&script));
    let agent = client.agent(&model()).require_terminal_tool();
    assert!(agent.turn("choose").run().await.result.is_err());
    assert!(script.requests().is_empty());
    let agent = agent.tools(Decide);
    let out = agent
        .clone()
        .budget(Budget::new().max_rounds(1))
        .turn("choose")
        .run()
        .await;
    assert!(matches!(
        out.result,
        Err(TurnError::BudgetExhausted(BudgetKind::Rounds))
    ));
    let out = agent.turn("choose").run().await;
    assert!(
        matches!(out.result, Err(TurnError::Failed(error)) if error.kind == protocol::ModelErrorKind::InvalidResponse)
    );
    assert_eq!(out.stats.rounds, 3);
    assert!(agent
        .hooks(Finish)
        .turn("choose")
        .run()
        .await
        .result
        .is_err());
}

fn mixed_reply() -> Vec<Value> {
    let mut reply = tool_reply("one", "read_file", json!({"path":"a"}));
    let mut second = tool_reply("two", "decide", json!({"send": true}));
    for event in &mut second[1..4] {
        event["index"] = json!(1);
    }
    reply.splice(4..4, second.drain(1..4));
    reply
}

#[tokio::test]
async fn standalone_tool_rejects_mixed_batch_then_repairs_and_finishes_at_limit() {
    let script = Script::new(vec![
        mixed_reply(),
        tool_reply("bad", "decide", json!({})),
        tool_reply("ok", "decide", json!({"send":false})),
    ]);
    let agent = Client::from(client(&script))
        .agent(&model())
        .tools(Decide)
        .tools(ReadFile::new(ToolExecutionMode::Concurrent))
        .on_event(|_, event| match event {
            TurnEvent::ToolStarted { tool_name, .. } => assert_eq!(tool_name, "decide"),
            TurnEvent::ToolFinished { result, .. } => {
                assert!(!serde_json::to_string(result).unwrap().contains("private"))
            }
            _ => {}
        })
        .budget(Budget::new().max_rounds(3).max_tool_calls(4));
    let out = agent.turn("choose").run().await;
    assert_eq!(
        out.tool_result::<Value>().unwrap(),
        json!({"private":false})
    );
    assert_eq!(out.stats.tool_calls, 4);
    assert_eq!(out.stats.tools_rejected, 2);
    assert_eq!(out.stats.tools_started, 2);
    assert!(out.final_text().is_err());
    assert!(!serde_json::to_string(&out.history)
        .unwrap()
        .contains("private"));
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert!(request_text(&requests[1]).contains("must be called alone"));
    assert!(request_text(&requests[2]).contains("send must be boolean"));
}

#[tokio::test]
async fn truncated_tool_batches_never_reach_dispatch_or_history() {
    let mut reply = tool_reply("id", "decide", json!({"send":true}));
    reply[4]["delta"]["stop_reason"] = json!("max_tokens");
    let script = Script::new(vec![reply]);
    let out = Client::from(client(&script))
        .agent(&model())
        .tools(Decide)
        .on_event(|_, event| {
            assert!(!matches!(
                event,
                TurnEvent::ToolStarted { .. } | TurnEvent::ResponseDraftAccepted
            ))
        })
        .turn("choose")
        .run()
        .await;
    assert_eq!(out.stats.tool_calls, 0);
    assert_eq!(out.stats.provider_attempts, 1);
    assert!(out.usage.has_any());
    assert!(!out
        .history
        .iter()
        .any(|item| matches!(item, HistoryItem::Assistant(step) if !step.invocations.is_empty())));
    assert!(
        matches!(out.tool_result::<Value>(), Err(smelt_sdk::OutcomeError::Turn(TurnError::Failed(error))) if error.kind == protocol::ModelErrorKind::InvalidResponse)
    );
}

#[tokio::test]
async fn truncated_text_is_not_an_answer_or_a_checkpoint() {
    let truncated = || {
        let mut reply = message_reply("partial");
        reply[0]["stop_reason"] = json!("max_tokens");
        reply
    };
    let mut stream = text_reply("partial");
    stream[4]["delta"]["stop_reason"] = json!("max_tokens");
    let script = Script::new(vec![truncated(), truncated(), stream]);
    let client = Client::from(client(&script));
    let error = client.ask(&model(), "ask").text().await.unwrap_err();
    assert_eq!(error.kind, protocol::ModelErrorKind::InvalidResponse);
    let agent = client.agent(&model()).compaction(Compaction::default());
    let history = [
        HistoryItem::user(Content::text("old")),
        HistoryItem::user(Content::text("recent")),
    ];
    assert_eq!(agent.summarize(&history).await.unwrap_err(), error);
    let out = agent.turn("ask").run().await;
    assert_eq!(out.result, Err(TurnError::Failed(error)));
    assert!(out.final_text().is_err());
}

#[tokio::test]
async fn budgets_reserve_whole_batches_and_reset_between_turns() {
    let script = Script::new(vec![
        mixed_reply(),
        tool_reply("a", "read_file", json!({"path":"a"})),
        text_reply("answer"),
    ]);
    let agent = Client::from(client(&script))
        .agent(&model())
        .tools(ReadFile::new(ToolExecutionMode::Concurrent))
        .budget(Budget::new().max_tool_calls(1).max_rounds(1));
    let batch = agent.turn("batch").run().await;
    assert_eq!(
        batch.result,
        Err(TurnError::BudgetExhausted(BudgetKind::ToolCalls))
    );
    assert_eq!(batch.stats.tool_calls, 0);
    let round = agent.turn("read").run().await;
    assert_eq!(
        round.result,
        Err(TurnError::BudgetExhausted(BudgetKind::Rounds))
    );
    assert_eq!(round.history.len(), 2);
    let answer = agent.turn("next").run().await;
    assert_eq!(answer.final_text().unwrap(), "answer");
    assert_eq!(answer.history.len(), 2);
}

#[tokio::test]
async fn tool_and_budget_exits_acknowledge_input_but_hook_finish_leaves_it_to_the_host() {
    struct Steer {
        tx: mpsc::UnboundedSender<Control>,
        withdrawn: Notify,
        finish: bool,
    }
    impl Steer {
        async fn queue(&self) {
            for (id, text) in [(1, "queued"), (2, "withdrawn")] {
                self.tx
                    .send(Control::Steer {
                        id: SteerId::new(id),
                        input: text.into(),
                    })
                    .unwrap();
            }
            self.tx
                .send(Control::Withdraw(vec![SteerId::new(2)]))
                .unwrap();
            self.withdrawn.notified().await;
        }
    }
    impl Hooks for Steer {
        fn prepare_request<'a>(
            &'a self,
            _: smelt_sdk::TurnContext,
            _: smelt_sdk::PreparedRequestMessages,
            _: u32,
        ) -> BoxFuture<'a, smelt_sdk::RequestDecision> {
            Box::pin(async move {
                if self.finish {
                    self.queue().await;
                    smelt_sdk::RequestDecision::Finish
                } else {
                    smelt_sdk::RequestDecision::Continue
                }
            })
        }
        fn on_response<'a>(
            &'a self,
            _: smelt_sdk::TurnContext,
            _: protocol::Message,
        ) -> BoxFuture<'a, Option<protocol::Message>> {
            Box::pin(async move {
                self.queue().await;
                None
            })
        }
    }
    for (finish, limit) in [(true, 0), (false, 0), (false, 1)] {
        let script = Script::new(vec![tool_reply("id", "decide", json!({"send":true}))]);
        let (tx, mut controls) = mpsc::unbounded_channel();
        let hooks = Steer {
            tx,
            withdrawn: Notify::new(),
            finish,
        };
        let acknowledged = Mutex::new(Vec::new());
        let events = |event| match event {
            TurnEvent::Withdrawn { .. } => hooks.withdrawn.notify_one(),
            TurnEvent::Steered { ids, .. } => acknowledged.lock().unwrap().extend(ids),
            _ => {}
        };
        let mut request = turn("choose");
        request.budget = Budget::new().max_tool_calls(limit);
        let services = Services {
            client: client(&script),
            clock: &RealClock,
            tools: &Decide,
            policy: &AllowAll,
            hooks: &hooks,
            events: &events,
        };
        let out = smelt_kernel::run(request, services, &mut controls).await;
        let ids = acknowledged.into_inner().unwrap();
        assert_eq!(out.stats.tool_calls, limit);
        if finish {
            assert_eq!(out.result, Ok(Completion::Finished));
            assert!(script.requests().is_empty() && ids.is_empty());
            assert_eq!(out.history.len(), 1);
            continue;
        }
        assert_eq!(script.requests().len(), 1);
        assert_eq!(ids, [SteerId::new(1)]);
        assert_eq!(out.history.len(), 2 + limit);
        assert!(
            matches!(out.history.last(), Some(HistoryItem::User { content, .. }) if content.as_text() == "queued")
        );
        if limit == 0 {
            assert_eq!(
                out.result,
                Err(TurnError::BudgetExhausted(BudgetKind::ToolCalls))
            );
        } else {
            assert!(matches!(out.result, Ok(Completion::Tool { .. })));
            assert!(matches!(out.history[1], HistoryItem::Assistant(_)));
        }
    }
}

#[tokio::test]
async fn timeout_cancels_tools_and_commits_a_paired_history_step() {
    let script = Script::new(vec![tool_reply("id", "read_file", json!({"path":"a"}))]);
    let tools = ReadFile::new(ToolExecutionMode::Sequential);
    let recorder = Recorder::default();
    let mut turn = turn("read");
    turn.budget = Budget::new().timeout(Duration::from_millis(100));
    let (_sender, mut controls) = mpsc::unbounded_channel();
    let out = smelt_kernel::run(
        turn,
        Services {
            client: client(&script),
            clock: &RealClock,
            tools: &tools,
            policy: &AllowAll,
            hooks: &NoHooks,
            events: &|event| recorder.record(event),
        },
        &mut controls,
    )
    .await;
    assert_eq!(
        out.result,
        Err(TurnError::BudgetExhausted(BudgetKind::Timeout))
    );
    assert!(tools.cancels.lock().unwrap()[0].is_cancelled());
    let HistoryItem::Assistant(step) = &out.history[1] else {
        panic!()
    };
    assert!(step.invocations[0].result.is_error);
    assert_eq!(
        recorder.milestones(),
        ["started read_file", "finished cancelled", "complete"]
    );
}

#[tokio::test]
async fn summary_survives_persistence_and_a_change_of_prefix() {
    let script = Script::new(vec![message_reply("saved context")]);
    let client = Client::from(client(&script));
    let agent = client.agent(&model()).compaction(Compaction {
        prefix: String::new(),
        ..Default::default()
    });
    let mut history = vec![
        HistoryItem::user(Content::text("old")),
        HistoryItem::user(Content::text("recent")),
    ];
    let summary = agent.summarize(&history).await.unwrap().unwrap();
    assert_eq!(summary.text(), "saved context");
    assert!(summary.apply(&mut history));
    let restored: Vec<HistoryItem> =
        serde_json::from_value(serde_json::to_value(history).unwrap()).unwrap();
    let agent = client.agent(&model()).compaction(Compaction::default());
    assert_eq!(agent.summarize(&restored).await.unwrap(), None);
    assert_eq!(
        protocol::history_to_messages(&restored)[0].content,
        Some(Content::text("saved context"))
    );
    assert!(protocol::transcript_block_kind_matches_history_item(
        "compacted",
        &restored[0]
    ));
}

#[tokio::test]
async fn cancellation_during_compaction_preserves_deferred_input() {
    struct Pause(Notify);
    impl Hooks for Pause {
        fn on_compact<'a>(
            &'a self,
            _: CompactionContext<'a>,
        ) -> BoxFuture<'a, Result<(), protocol::ModelError>> {
            self.0.notify_one();
            Box::pin(std::future::pending())
        }
    }
    let script = Script::new(vec![message_reply("summary")]);
    let recorder = Recorder::default();
    let pause = Pause(Notify::new());
    let mut request = turn("current");
    request
        .history
        .push(HistoryItem::user(Content::text("previous")));
    request.compaction = Some(Compaction {
        threshold: Some(Threshold::Tokens(20)),
        ..Default::default()
    });
    let (tx, mut controls) = mpsc::unbounded_channel();
    let services = Services {
        client: client(&script),
        clock: &RealClock,
        tools: &smelt_kernel::NoTools,
        policy: &AllowAll,
        hooks: &pause,
        events: &|event| recorder.record(event),
    };
    let host = async {
        pause.0.notified().await;
        tx.send(Control::Steer {
            id: SteerId::new(9),
            input: StartTurnInput::user(Content::text("queued")),
        })
        .unwrap();
        tx.send(Control::Cancel).unwrap();
    };
    let (out, ()) = tokio::join!(smelt_kernel::run(request, services, &mut controls), host);
    assert_eq!(out.result, Err(TurnError::Interrupted));
    assert_eq!(out.stats.compactions, 0);
    assert_eq!(
        recorder.compactions(),
        [CompactionState::Started, CompactionState::Stopped]
    );
    assert!(
        matches!(out.history.as_slice(), [HistoryItem::User { .. }, HistoryItem::User { .. }, HistoryItem::User { content, .. }] if content.as_text() == "queued")
    );
}

struct Observe(Arc<Mutex<Vec<CompactionReason>>>);
impl Hooks for Observe {
    fn on_compact<'a>(
        &'a self,
        context: CompactionContext<'a>,
    ) -> BoxFuture<'a, Result<(), protocol::ModelError>> {
        assert_eq!(context.session_id, "notes");
        assert_eq!(
            context.turn_id,
            (context.reason != CompactionReason::Manual).then_some(1)
        );
        self.0.lock().unwrap().push(context.reason);
        assert_eq!(context.history.len(), context.summarized_history.len() + 1);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn explicit_and_threshold_compaction_share_the_same_lifecycle() {
    let script = Script::new(vec![
        message_reply("old summary"),
        message_reply("updated summary"),
        text_reply("answer"),
    ]);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let usage_turns = Arc::new(Mutex::new(Vec::new()));
    let turns = usage_turns.clone();
    let agent = Client::from(client(&script))
        .agent(&model())
        .session_id("notes")
        .hooks(Observe(observed.clone()))
        .on_event(move |context, event| {
            assert_eq!(context.session_id, "notes");
            if matches!(event, TurnEvent::TokenUsage { .. }) {
                turns.lock().unwrap().push(context.turn_id);
            }
        })
        .compaction(Compaction {
            threshold: Some(Threshold::Tokens(20)),
            prompt: CompactionPrompt::Replace("Preserve facts".into()),
            prefix: "Notes:".into(),
            ..Default::default()
        });
    let mut history = vec![
        HistoryItem::user(Content::text("old")),
        HistoryItem::user(Content::text("recent ".repeat(40))).with_sent_at_ms(42),
    ];
    let retained = history[1].clone();
    let summary = agent.summarize(&history).await.unwrap().unwrap();
    assert!(summary.apply(&mut history));
    assert_eq!(history[1], retained);
    assert_eq!(agent.summarize(&history).await.unwrap(), None);
    let out = agent.turn("now").history(history).run().await;
    assert_eq!(out.final_text().unwrap(), "answer");
    assert_eq!(*usage_turns.lock().unwrap(), [None, Some(1), Some(1)]);
    assert_eq!(
        *observed.lock().unwrap(),
        [CompactionReason::Manual, CompactionReason::Threshold]
    );
    let requests = script.requests();
    let prompt = request_text(&requests[0]);
    assert!(prompt.contains("Preserve facts"));
    assert!(!prompt.contains("CHECKPOINT"));
    assert!(!prompt.contains("recent"));
    let request = request_text(&requests[2]);
    assert!(request.contains("Notes:") && request.contains("updated summary"));
    assert!(!request.contains("old summary"));
}

#[tokio::test]
async fn a_summary_shares_the_settings_of_turns_and_applies_after_one() {
    let script = Script::new(vec![message_reply("the past"), text_reply("answer")]);
    let agent = Client::from(client(&script)).agent(&model());
    let agent = agent
        .system_prompt("Speak plainly.")
        .tools(ReadFile::new(ToolExecutionMode::Concurrent));
    let history = vec![
        HistoryItem::user(Content::text("old")),
        HistoryItem::user(Content::text("recent")),
    ];
    let limited = |tokens| {
        agent.clone().compaction(Compaction {
            threshold: Some(Threshold::Tokens(tokens)),
            ..Default::default()
        })
    };
    assert!(!agent.needs_summary(&history));
    assert!(!limited(10_000).needs_summary(&history));
    assert!(limited(10).needs_summary(&history));
    assert!(!limited(10).needs_summary(&history[1..]));
    let (summarizer, snapshot) = (agent.clone(), history.clone());
    let summary = tokio::spawn(async move { summarizer.summarize(&snapshot).await })
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(summary.covered(), &history[..1]);

    let mut history = agent.turn("now").history(history).run().await.history;
    assert!(summary.apply(&mut history));
    assert_eq!(history.len(), 4, "summary, recent, now, answer");
    let requests = script.requests();
    assert_eq!(requests[0]["system"][0]["text"], "Speak plainly.");
    assert_eq!(
        requests[0]["system"][0]["text"],
        requests[1]["system"][0]["text"]
    );
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
}

#[tokio::test]
async fn one_summary_makes_room_for_the_rest_of_a_turn() {
    let mut replies = vec![message_reply("summary")];
    replies.extend((0..8).map(|n| {
        let id = n.to_string();
        tool_reply(&id, "read_file", json!({"path": id}))
    }));
    replies.push(text_reply("done"));
    let agent = Client::from(client(&Script::new(replies)))
        .agent(&model())
        .tools(ReadFile::new(ToolExecutionMode::Concurrent))
        .compaction(Compaction {
            threshold: Some(Threshold::Tokens(16_000)),
            keep_tokens: 16_000,
            ..Default::default()
        });
    let history = vec![HistoryItem::user(Content::text("a".repeat(8_000))); 20];
    let out = agent.turn("go").history(history).run().await;
    assert_eq!(out.final_text().unwrap(), "done");
    assert_eq!(out.stats.compactions, 1);
}

#[tokio::test]
async fn a_failed_compaction_hook_keeps_the_history() {
    struct Refuse;
    impl Hooks for Refuse {
        fn on_compact<'a>(
            &'a self,
            _: CompactionContext<'a>,
        ) -> BoxFuture<'a, Result<(), protocol::ModelError>> {
            Box::pin(async { Err(protocol::ModelError::empty_answer(None)) })
        }
    }
    let script = Script::new(vec![message_reply("summary")]);
    let states = Arc::new(Mutex::new(Vec::new()));
    let seen = states.clone();
    let agent = Client::from(client(&script))
        .agent(&model())
        .hooks(Refuse)
        .on_event(move |_, event| {
            if let TurnEvent::Compaction { state } = event {
                seen.lock().unwrap().push(state.clone());
            }
        });
    let history = [
        HistoryItem::user(Content::text("old")),
        HistoryItem::user(Content::text("recent")),
    ];
    let error = agent.summarize(&history).await.unwrap_err();
    assert_eq!(
        *states.lock().unwrap(),
        [
            CompactionState::Started,
            CompactionState::Failed {
                message: Some(error.message)
            }
        ]
    );
}

#[tokio::test]
async fn host_recovery_retries_with_queued_input_before_spending_another_round() {
    struct Repair(mpsc::UnboundedSender<Control>);
    impl Hooks for Repair {
        fn recover_context_limit<'a>(
            &'a self,
            _: smelt_sdk::TurnContext,
            _: Vec<protocol::Message>,
        ) -> BoxFuture<'a, smelt_sdk::RequestDecision> {
            Box::pin(async move {
                self.0
                    .send(Control::Steer {
                        id: SteerId::new(3),
                        input: "follow up".into(),
                    })
                    .unwrap();
                tokio::task::yield_now().await;
                smelt_sdk::RequestDecision::ReplaceHistory(vec![HistoryItem::user(Content::text(
                    "shorter",
                ))])
            })
        }
    }
    let script = Script::new(vec![
        error_reply(r#"{"error":{"message":"prompt is too long"}}"#),
        text_reply("answer"),
    ]);
    let (tx, mut controls) = mpsc::unbounded_channel();
    let mut request = turn("original");
    request
        .history
        .push(HistoryItem::user(Content::text("previous")));
    request.budget = Budget::new().max_rounds(1);
    request.compaction = Some(Compaction::default());
    let services = Services {
        client: client(&script),
        clock: &RealClock,
        tools: &smelt_kernel::NoTools,
        policy: &AllowAll,
        hooks: &Repair(tx),
        events: &|_| {},
    };
    let out = smelt_kernel::run(request, services, &mut controls).await;
    assert_eq!(out.final_text().unwrap(), "answer");
    assert_eq!(out.stats.rounds, 1);
    assert_eq!(out.stats.provider_attempts, 2);
    assert_eq!(out.stats.compactions, 0);
    let retry = request_text(&script.requests()[1]);
    assert!(!retry.contains("original"));
    assert!(retry.find("shorter").unwrap() < retry.find("follow up").unwrap());
}

#[tokio::test]
async fn context_repair_runs_the_hook_once_and_preserves_history_on_failure() {
    let script = Script::new(vec![
        error_reply(r#"{"error":{"message":"prompt is too long"}}"#),
        error_reply("failed to summarize"),
    ]);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let agent = Client::from(client(&script))
        .agent(&model())
        .session_id("notes")
        .hooks(Observe(observed.clone()))
        .compaction(Compaction::default());
    let old = HistoryItem::user(Content::text("previous"));
    let out = agent
        .turn("question")
        .history(vec![old.clone()])
        .run()
        .await;
    assert!(matches!(out.result, Err(TurnError::Failed(_))));
    assert!(out.final_text().is_err());
    assert_eq!(out.history[0], old);
    assert_eq!(*observed.lock().unwrap(), [CompactionReason::ContextLimit]);
}

struct Finish;
impl Hooks for Finish {
    fn prepare_request<'a>(
        &'a self,
        _: smelt_sdk::TurnContext,
        _: smelt_kernel::PreparedRequestMessages,
        _: u32,
    ) -> BoxFuture<'a, smelt_kernel::RequestDecision> {
        Box::pin(async { smelt_kernel::RequestDecision::Finish })
    }
}

#[tokio::test]
async fn cancelled_and_hook_finished_turns_never_return_a_previous_answer() {
    let script = Script::new(vec![text_reply("previous")]);
    let first = Client::from(client(&script))
        .agent(&model())
        .turn("first")
        .run()
        .await;
    let agent = Client::from(client(&script)).agent(&model()).hooks(Finish);
    let finished = agent.resume(first.history).run().await;
    assert_eq!(finished.result, Ok(Completion::Finished));
    assert!(finished.final_text().is_err());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let stopped = agent.turn("next").cancel(cancel).run().await;
    assert_eq!(stopped.result, Err(TurnError::Interrupted));
    assert!(stopped.meta.interrupted);
    assert_eq!(script.requests().len(), 1);
}

#[tokio::test]
async fn ordinary_json_results_go_to_the_model_even_in_mixed_execution_modes() {
    struct Lookup;
    impl Tools for Lookup {
        fn definitions(&self) -> Vec<ToolDefinition> {
            Decide.definitions()
        }
        fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
            Some(if name == "read_file" {
                ToolExecutionMode::Sequential
            } else {
                ToolExecutionMode::Concurrent
            })
        }
        fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
            Box::pin(async move { ToolResult::Json(json!(format!("result:{}", call.name))) })
        }
    }
    let script = Script::new(vec![mixed_reply(), text_reply("done")]);
    let outcome = Client::from(client(&script))
        .agent(&model())
        .tools(Lookup)
        .turn("two calls")
        .run()
        .await;
    assert_eq!(outcome.final_text().unwrap(), "done");
    let retry = request_text(&script.requests()[1]);
    assert!(retry.contains("result:read_file") && retry.contains("result:decide"));
}

#[cfg(feature = "typed-tools")]
#[tokio::test]
async fn shared_agent_keeps_turn_identity_local_to_hooks_policies_and_handlers() {
    use smelt_sdk::{Policy, Tool, TurnContext, Verdict};
    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<(String, u64)>>>);
    impl Seen {
        fn record(&self, context: &TurnContext) {
            self.0
                .lock()
                .unwrap()
                .push((context.session_id.to_string(), context.turn_id));
        }
    }
    impl Policy for Seen {
        fn check<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Verdict> {
            self.record(&call.context);
            Box::pin(std::future::ready(Verdict::Allow))
        }
    }
    impl Hooks for Seen {
        fn on_tool_results(
            &self,
            context: TurnContext,
            _: &mut [protocol::ToolInvocation],
            _: &[HistoryItem],
        ) {
            self.record(&context);
        }
    }
    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct Args {}
    let script = Script::new(vec![
        tool_reply("a", "who", json!({})),
        tool_reply("b", "who", json!({})),
    ]);
    let policy = Seen::default();
    let hook = Seen::default();
    let tool = Tool::new("who", "Identify this turn", |_: Args, ctx| async move {
        tokio::task::yield_now().await;
        Ok::<_, &'static str>((ctx.session_id.to_string(), ctx.turn_id))
    })
    .unwrap()
    .terminal();
    let events = Seen::default();
    let observer = events.clone();
    let agent = Client::from(client(&script))
        .agent(&model())
        .session_id("one")
        .tools(tool)
        .policy(policy.clone())
        .hooks(hook.clone())
        .on_event(move |context, event| {
            if let TurnEvent::ToolStarted { .. } = event {
                observer
                    .0
                    .lock()
                    .unwrap()
                    .push((context.session_id.to_owned(), context.turn_id.unwrap()));
            }
        });
    let (first, second) = tokio::join!(
        agent.turn("who").turn_id(7).run(),
        agent.clone().session_id("two").turn("who").turn_id(8).run(),
    );
    let expected = [("one".to_owned(), 7), ("two".to_owned(), 8)];
    assert_eq!(first.tool_result::<(String, u64)>().unwrap(), expected[0]);
    assert_eq!(second.tool_result::<(String, u64)>().unwrap(), expected[1]);
    for seen in [policy, hook, events] {
        let mut seen = seen.0.lock().unwrap();
        seen.sort();
        assert_eq!(*seen, expected);
    }
}

#[tokio::test]
async fn composed_policies_short_circuit_and_cannot_finish_a_denied_call() {
    use smelt_kernel::{Policy, Verdict};
    struct Deny;
    impl Policy for Deny {
        fn check<'a>(&'a self, _: &'a ToolCall) -> BoxFuture<'a, Verdict> {
            Box::pin(async { Verdict::Deny(ToolOutcome::error("denied")) })
        }
    }
    struct Unreachable;
    impl Policy for Unreachable {
        fn check<'a>(&'a self, _: &'a ToolCall) -> BoxFuture<'a, Verdict> {
            panic!("already denied")
        }
    }
    let script = Script::new(vec![
        tool_reply("a", "decide", json!({"send":true})),
        text_reply("denied"),
    ]);
    let out = Client::from(client(&script))
        .agent(&model())
        .tools(Decide)
        .policy(Deny)
        .policy(Unreachable)
        .turn("decide")
        .run()
        .await;
    assert_eq!(out.final_text().unwrap(), "denied");
    assert_eq!(out.stats.tool_calls, 1);
    assert_eq!(out.stats.tools_rejected, 1);
    assert_eq!(out.stats.tools_started, 0);
}

#[tokio::test]
async fn response_hooks_compose_before_the_answer_is_committed() {
    struct Suffix(&'static str);
    impl Hooks for Suffix {
        fn on_response<'a>(
            &'a self,
            _: smelt_sdk::TurnContext,
            mut message: protocol::Message,
        ) -> BoxFuture<'a, Option<protocol::Message>> {
            Box::pin(async move {
                let text = message.content.unwrap().text_content().into_owned();
                message.content = Some(Content::text(text + self.0));
                Some(message)
            })
        }
    }
    let script = Script::new(vec![text_reply("answer")]);
    let out = Client::from(client(&script))
        .agent(&model())
        .hooks(Suffix("1"))
        .hooks(Suffix("2"))
        .turn("ask")
        .run()
        .await;
    assert_eq!(out.final_text().unwrap(), "answer12");
}

#[tokio::test]
async fn resume_answers_what_a_cancelled_turn_left_without_adding_input() {
    let script = Script::new(vec![text_reply("answer")]);
    let agent = Client::from(client(&script)).agent(&model());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let stopped = agent.turn("question").cancel(cancel).run().await;
    let asked = stopped.history.len();

    let resumed = agent.resume(stopped.history).run().await;

    assert_eq!(resumed.final_text().unwrap(), "answer");
    assert_eq!(resumed.history.len(), asked + 1);
}
