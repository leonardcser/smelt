//! Scripted agent operations and the cooperative end-of-scenario drain.

use super::*;
use tokio::io::AsyncWriteExt;

impl Sim {
    async fn send(&mut self, frame: Value) {
        if frame["type"] == "system" && frame["subtype"] == "compact_boundary" {
            self.compactions += 1;
        }
        self.peer.as_mut().expect("live peer").sent(&frame);
        let mut line = frame.to_string();
        line.push('\n');
        self.send_raw(line.as_bytes()).await;
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        let Some(stdout) = self.peer.as_mut().and_then(|peer| peer.stdout.as_mut()) else {
            return;
        };
        // smelt may have closed its end; Claude Code's writes then fail.
        let _ = stdout.write_all(bytes).await;
    }

    /// Claude Code exits: both pipes close.
    pub(super) fn exit(&mut self) {
        let Some(peer) = self.live_peer() else {
            return;
        };
        peer.stdout = None;
        peer.reader.abort();
        peer.closed = true;
    }

    pub(super) async fn claude_code(&mut self, op: Op) {
        let Some(peer) = self.live_peer() else { return };
        // The peer can answer initialization or emit malformed bytes before
        // initialization, but it cannot start tasks or answer prompts yet.
        if !peer.initialized && !matches!(op, Op::Init { .. } | Op::Garbage { .. }) {
            self.answer_init(true).await;
            self.quiesce().await;
            if !self.live_peer().is_some_and(|peer| peer.initialized) {
                return;
            }
        }
        match op {
            Op::Init { ok } => self.answer_init(ok).await,
            Op::Reply { pick, how } => {
                let peer = self.peer.as_mut().expect("live peer");
                let pending: Vec<usize> = (0..peer.requests.len())
                    .filter(|&index| peer.requests[index].1["subtype"] != "initialize")
                    .collect();
                if let Some(&index) = pick_from(&pending, pick) {
                    let (id, request) = peer.requests.remove(index);
                    self.reply(&id, &request, how).await;
                }
            }
            Op::Take { pick, how } => {
                let peer = self.peer.as_mut().expect("live peer");
                if !peer.inbox.is_empty() {
                    let index = usize::from(pick) % peer.inbox.len();
                    let message = peer.inbox.remove(index);
                    self.take(message, how).await;
                }
            }
            Op::State { state } => {
                let state = ["idle", "running", "requires_action"][usize::from(state) % 3];
                // Session status does not answer an outstanding prompt. Only
                // a result closes a root response, independently of idle.
                self.send(json!({"type":"system", "subtype":"session_state_changed",
                "state":state, "sdk_host_only":true}))
                    .await;
            }
            Op::Stream { op, words } => self.stream(op, words).await,
            Op::Assistant {
                text,
                thinking,
                tools,
                usage,
            } => {
                let mut blocks = Vec::new();
                if let Some(words) = thinking {
                    blocks.push(
                        json!({"type":"thinking", "thinking":words_text(words), "signature":""}),
                    );
                }
                if let Some(words) = text {
                    blocks.push(json!({"type":"text", "text":words_text(words)}));
                }
                for spec in tools.iter().take(MAX_TOOLS_PER_MESSAGE) {
                    blocks.push(self.tool_use(*spec, None));
                }
                let uuid = self.id("message");
                let mut frame = json!({"type":"assistant", "uuid":uuid, "parent_tool_use_id":null,
                "message":{"id":uuid, "content":blocks}});
                if usage {
                    frame["message"]["usage"] = json!({"input_tokens":1200, "output_tokens":30,
                    "cache_read_input_tokens":800});
                }
                self.peer.as_mut().expect("live peer").busy = true;
                self.send(frame).await;
            }
            Op::ApiError { limit } => {
                let uuid = self.id("message");
                let mut frame = json!({"type":"assistant", "uuid":uuid, "parent_tool_use_id":null,
                "is_api_error_message":true, "api_error_status":429,
                "message":{"id":uuid, "model":"<synthetic>",
                    "content":[{"type":"text", "text":"API Error"}]}});
                if limit % 3 != 0 {
                    let resets_at = 1_700_000_000u64 + 3600;
                    frame["error"] = json!("rate_limit");
                    frame["api_error"] = json!(if limit % 3 == 1 {
                        "usage_limit_reached"
                    } else {
                        "rate_limited"
                    });
                    if limit % 2 == 0 {
                        frame["api_error_params"] = json!({"rate_limit_info":
                        {"status":"rejected", "resetsAt":resets_at}});
                    }
                }
                self.send(frame).await;
            }
            Op::RateLimit {
                rejected,
                resets_in,
            } => {
                let status = if rejected {
                    "rejected"
                } else {
                    "allowed_warning"
                };
                self.send(
                    json!({"type":"rate_limit_event", "session_id":NATIVE_SESSION,
                "rate_limit_info":{"status":status,
                    "resetsAt":1_700_000_000u64 + u64::from(resets_in),
                    "rateLimitType":"five_hour"}}),
                )
                .await;
            }
            Op::ToolResult { pick, outcome } => {
                if let Some(index) = self.pick_call(pick, |call| !call.done) {
                    self.tool_result(index, outcome).await;
                }
            }
            Op::Hook { pick } => {
                if let Some(index) = self.pick_call(pick, |call| !call.done) {
                    self.hook(index).await;
                }
            }
            Op::CanUse { pick } => {
                if let Some(index) = self.pick_call(pick, |call| !call.done) {
                    let peer = self.peer.as_ref().expect("live peer");
                    let call = &peer.calls[index];
                    let request = json!({"subtype":"can_use_tool", "tool_name":call.name,
                    "tool_use_id":call.id, "input":call.args});
                    self.control(request).await;
                }
            }
            Op::Edited { pick } => {
                let edits = |call: &Call| !call.done && matches!(call.name, "Edit" | "Write");
                if let Some(index) = self.pick_call(pick, edits) {
                    let peer = self.peer.as_ref().expect("live peer");
                    let call = &peer.calls[index];
                    // Claude Code ran the edit before its PostToolUse hook.
                    let _ = std::fs::write(peer.cwd.join(EDITED_FILE), EDITED_AFTER);
                    let request = json!({"subtype":"hook_callback", "callback_id":"smelt-edited",
                    "tool_use_id":call.id, "input":{"hook_event_name":"PostToolUse",
                        "tool_name":call.name, "tool_input":call.args}});
                    self.control(request).await;
                }
            }
            Op::Mcp { kind } => {
                let rpc = match kind % 5 {
                    0 => json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
                    1 => json!({"jsonrpc":"2.0", "id":1, "method":"initialize",
                    "params":{"protocolVersion":"2024-11-05"}}),
                    2 => json!({"jsonrpc":"2.0", "id":2, "method":"tools/list"}),
                    3 => json!({"jsonrpc":"2.0", "id":3, "method":"tools/call",
                    "params":{"name":"sim_tool", "arguments":{"text":"x"}}}),
                    _ => json!({"jsonrpc":"2.0", "id":4, "method":"unknown"}),
                };
                self.control(
                    json!({"subtype":"mcp_message", "server_name":"smelt", "message":rpc}),
                )
                .await;
            }
            Op::CancelControl { pick } => {
                let peer = self.peer.as_mut().expect("live peer");
                let waiting: Vec<usize> = (0..peer.own.len())
                    .filter(|&index| peer.own[index].answers == 0 && !peer.own[index].cancelled)
                    .collect();
                if let Some(&index) = pick_from(&waiting, pick) {
                    peer.own[index].cancelled = true;
                    let id = peer.own[index].id.clone();
                    self.send(json!({"type":"control_cancel_request", "request_id":id}))
                        .await;
                }
            }
            Op::Result { kind } => self.result(kind).await,
            Op::Compact { phase, tokens } => self.compact(phase, tokens).await,
            Op::TaskStart {
                agent,
                pick,
                background,
                restart,
            } => self.task_start(agent, pick, background, restart).await,
            Op::TaskUpdate { pick, patch } => {
                if let Some(index) = self.pick_task(pick, |task| task.live) {
                    let peer = self.peer.as_mut().expect("live peer");
                    let task = &mut peer.tasks[index];
                    let patch = match patch % 5 {
                        0 => json!({"status":"running"}),
                        1 => json!({"status":"completed"}),
                        2 => json!({"status":"killed"}),
                        3 => json!({"status":"paused"}),
                        _ => json!({"is_backgrounded":true}),
                    };
                    if patch["status"] == "killed" {
                        task.patched_terminal = true;
                    }
                    if patch["is_backgrounded"] == true {
                        task.background = true;
                    }
                    let frame = json!({"type":"system", "subtype":"task_updated",
                    "task_id":task.id, "patch":patch});
                    self.send(frame).await;
                }
            }
            Op::TaskNotify {
                pick,
                status,
                waiting,
            } => self.task_notify(pick, status, waiting).await,
            Op::TaskProgress { pick } => {
                if let Some(index) = self.pick_task(pick, |task| task.live) {
                    let description = self.id("progress");
                    let peer = self.peer.as_ref().expect("live peer");
                    let task = &peer.tasks[index];
                    let frame = json!({"type":"system", "subtype":"task_progress",
                    "task_id":task.id, "tool_use_id":task.launch, "description":description});
                    self.send(frame).await;
                }
            }
            Op::TasksChanged { mask } => self.tasks_changed(mask).await,
            Op::Child { pick, kind } => self.child(pick, kind).await,
            Op::PeerMessage { words, repeat } => {
                let uuid = self.id("peer");
                let marker = self.marker("peer");
                let body = format!("{marker} {}", words_text(words));
                let frame = json!({"type":"user", "isReplay":true, "isSynthetic":true,
                "uuid":uuid, "parent_tool_use_id":null,
                "message":{"role":"user", "content":format!(
                    "<cross-session-message from=\"uds:/peer.sock\" from-name=\"worker\">\n{body}\n</cross-session-message>")},
                "origin":{"kind":"peer", "from":"uds:/peer.sock", "name":"worker", "body":body}});
                self.expected.push(Expected {
                    marker,
                    what: "another agent's message",
                });
                self.send(frame.clone()).await;
                if repeat {
                    self.send(frame).await;
                }
            }
            Op::Mutate { base, key, value } => {
                let mut frame = self.base_frame(base);
                let keys = [
                    "type",
                    "subtype",
                    "uuid",
                    "session_id",
                    "request_id",
                    "message",
                    "event",
                    "task_id",
                    "tool_use_id",
                    "parent_tool_use_id",
                    "status",
                    "is_error",
                    "result",
                    "request",
                    "response",
                    "state",
                    "isReplay",
                    "usage",
                    "modelUsage",
                    "total_cost_usd",
                ];
                let key = keys[usize::from(key) % keys.len()];
                frame[key] = value.to_value(3);
                self.send(frame).await;
            }
            Op::Garbage { kind } => {
                let bytes: &[u8] = match kind % 6 {
                    0 => b"{broken\n",
                    1 => b"Claude Code is starting\n",
                    2 => b"\n   \n",
                    3 => b"[1,2,3]\n",
                    4 => b"{\"type\":\"system\",\"subtype\":",
                    _ => b"{\"type\":\"unknown_kind\",\"value\":[1,{\"a\":null}]}\n",
                };
                self.send_raw(bytes).await;
                if kind % 6 == 4 {
                    // The rest of a frame split across reads.
                    tokio::task::yield_now().await;
                    self.send_raw(b"\"status\",\"status\":null}\n").await;
                }
            }
            _ => unreachable!("user ops are applied by `apply`"),
        }
    }

    /// A realistic frame of kind `base`, for a mutation to break.
    fn base_frame(&mut self, base: u8) -> Value {
        let call = self
            .peer
            .as_ref()
            .and_then(|peer| peer.calls.last())
            .map_or_else(|| "call-0".to_owned(), |call| call.id.clone());
        match base % 8 {
            0 => json!({"type":"result", "subtype":"success", "is_error":false,
            "session_id":NATIVE_SESSION, "result":"done", "usage":{"input_tokens":1, "output_tokens":1}}),
            1 => json!({"type":"assistant", "uuid":self.id("message"), "parent_tool_use_id":null,
            "message":{"content":[{"type":"tool_use", "id":self.id("call"), "name":"Bash",
                "input":{"command":"ls"}}]}}),
            2 => json!({"type":"user", "message":{"content":[{"type":"tool_result",
            "tool_use_id":call, "content":"out"}]}}),
            3 => json!({"type":"stream_event", "event":{"type":"content_block_delta", "index":0,
            "delta":{"type":"text_delta", "text":"x"}}}),
            4 => json!({"type":"system", "subtype":"task_started", "task_id":self.id("agent"),
            "task_type":"local_agent", "tool_use_id":call, "is_backgrounded":true}),
            5 => json!({"type":"control_request", "request_id":self.id("mutated"),
            "request":{"subtype":"hook_callback", "callback_id":"smelt-permission",
                "tool_use_id":call, "input":{"tool_name":"Bash", "tool_input":{"command":"ls"}}}}),
            6 => json!({"type":"system", "subtype":"compact_boundary",
            "compact_metadata":{"pre_tokens":10, "post_tokens":5}}),
            _ => json!({"type":"control_response", "response":{"subtype":"success",
            "request_id":"smelt-context", "response":{"totalTokens":5}}}),
        }
    }

    async fn answer_init(&mut self, ok: bool) {
        let peer = self.peer.as_mut().expect("live peer");
        let Some(index) = peer
            .requests
            .iter()
            .position(|(_, request)| request["subtype"] == "initialize")
        else {
            return;
        };
        let (id, _) = peer.requests.remove(index);
        peer.initialized = ok;
        let response = if ok {
            json!({"type":"control_response", "response":{"subtype":"success", "request_id":id,
            "response":{"models":[{"value":"default", "displayName":"Default"},
                {"value":"opus", "displayName":"Opus", "supportsEffort":true}]}}})
        } else {
            json!({"type":"control_response", "response":{"subtype":"error", "request_id":id,
            "error":"not logged in"}})
        };
        self.send(response).await;
    }

    /// Claude Code answers smelt's control request `id`.
    async fn reply(&mut self, id: &str, request: &Value, how: u8) {
        let error = how % 5 == 4;
        let response = if error {
            json!({"subtype":"error", "request_id":id, "error":"refused"})
        } else {
            let answer = match request["subtype"].as_str() {
                Some("interrupt") => json!({"still_queued":[]}),
                Some("get_context_usage") => json!({"totalTokens":1234, "maxTokens":200_000}),
                Some("cancel_async_message") => {
                    let cancelled = how.is_multiple_of(2);
                    let uuid = request["message_uuid"].as_str().unwrap_or_default();
                    let peer = self.peer.as_mut().expect("live peer");
                    let queued = peer
                        .inbox
                        .iter()
                        .position(|message| message.uuid.as_deref() == Some(uuid));
                    // Claude Code can cancel only what it has not taken.
                    let cancelled = cancelled && queued.is_some();
                    if let Some(index) = queued.filter(|_| cancelled) {
                        let message = peer.inbox.remove(index);
                        self.forbidden.extend(message.marker);
                    }
                    json!({"cancelled":cancelled})
                }
                Some("set_cwd") => {
                    let path = request["path"].clone();
                    match how % 4 {
                        0 | 1 => {
                            if let Some(peer) = self.peer.as_mut() {
                                peer.cwd = PathBuf::from(path.as_str().unwrap_or_default());
                            }
                            json!({"status":"ok", "cwd":path, "changed":true})
                        }
                        2 if request["trust_accepted"] != true => {
                            json!({"status":"needs_trust", "directory":path, "trust_root":path})
                        }
                        _ => json!({"status":"denied", "reason":"not allowed"}),
                    }
                }
                Some("get_task_output") => {
                    let output = format!("line {how}\nhalf");
                    json!({"output":output, "total_bytes":output.len() + usize::from(how),
                    "truncated":false})
                }
                _ => json!({}),
            };
            json!({"subtype":"success", "request_id":id, "response":answer})
        };
        self.send(json!({"type":"control_response", "response":response}))
            .await;
        if request["subtype"] == "stop_task" && !error {
            // Claude Code reports the stopped task like any other end.
            let task = request["task_id"].as_str().unwrap_or_default().to_owned();
            if let Some(index) = self.pick_task_by_id(&task) {
                self.notify(index, 2, 0).await;
            }
        }
    }

    /// Claude Code takes a message: it says it starts on it, echoes it, or both.
    async fn take(&mut self, message: Message, how: u8) {
        let lifecycle = how % 3 != 1;
        // The lifecycle event starts a prompt, but a follow-up is only
        // acknowledged by its replay. Don't drop that acknowledgement.
        let echo = message.followup || how % 3 != 2 || message.uuid.is_none();
        let peer = self.peer.as_mut().expect("live peer");
        peer.busy = true;
        if let (Some(marker), Some(active)) = (&message.marker, self.active) {
            // A follow-up of the open turn joins its history once taken.
            if echo {
                if let Some(steer) = self
                    .steers
                    .iter()
                    .find(|steer| steer.marker == *marker && steer.turn == active)
                {
                    self.echoed.push(steer.id);
                } else if marker.starts_with("[note-") {
                    self.expected.push(Expected {
                        marker: marker.clone(),
                        what: "a note smelt sent",
                    });
                }
            }
        }
        if let Some(uuid) = &message.uuid {
            if lifecycle {
                self.send(
                    json!({"type":"command_lifecycle", "command_uuid":uuid, "state":"started"}),
                )
                .await;
            }
            if echo {
                self.send(json!({"type":"user", "isReplay":true, "uuid":uuid,
                "message":message.message, "parent_tool_use_id":null}))
                    .await;
            }
        }
    }

    async fn stream(&mut self, op: u8, words: u8) {
        let message = self.id("message");
        let peer = self.peer.as_mut().expect("live peer");
        peer.busy = true;
        let event = match (op % 8, peer.stream.as_mut()) {
            (0, _) | (_, None) => {
                peer.stream = Some(Stream {
                    message: message.clone(),
                    next_index: 0,
                    open: Vec::new(),
                });
                json!({"type":"message_start", "message":{"id":message}})
            }
            (1, Some(stream)) => {
                let index = stream.next_index;
                stream.next_index += 1;
                stream.open.push((index, Block::Text));
                json!({"type":"content_block_start", "index":index, "content_block":{"type":"text", "text":""}})
            }
            (2, Some(stream)) => {
                let index = stream.next_index;
                stream.next_index += 1;
                stream.open.push((index, Block::Thinking));
                json!({"type":"content_block_start", "index":index, "content_block":{"type":"thinking", "thinking":""}})
            }
            (3, Some(stream)) => {
                let index = stream.next_index;
                stream.next_index += 1;
                stream.open.push((index, Block::Tool));
                let tool = TOOLS[usize::from(words) % TOOLS.len()];
                json!({"type":"content_block_start", "index":index,
                "content_block":{"type":"tool_use", "id":format!("{}-call", stream.message), "name":tool, "input":{}}})
            }
            (4 | 5, Some(stream)) => match stream.open.last() {
                Some((index, Block::Thinking)) => {
                    json!({"type":"content_block_delta", "index":index,
                "delta":{"type":"thinking_delta", "thinking":words_text(words)}})
                }
                Some((index, Block::Tool)) => json!({"type":"content_block_delta", "index":index,
                "delta":{"type":"input_json_delta", "partial_json":"{\"command\":"}}),
                Some((index, Block::Text)) => json!({"type":"content_block_delta", "index":index,
                "delta":{"type":"text_delta", "text":words_text(words)}}),
                None => json!({"type":"content_block_delta", "index":0,
                "delta":{"type":"text_delta", "text":words_text(words)}}),
            },
            (6, Some(stream)) => match stream.open.pop() {
                Some((index, _)) => json!({"type":"content_block_stop", "index":index}),
                None => json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"}}),
            },
            (_, Some(_)) => {
                peer.stream = None;
                json!({"type":"message_stop"})
            }
        };
        self.send(json!({"type":"stream_event", "event":event, "parent_tool_use_id":null}))
            .await;
    }

    /// A tool call block of the main agent or child `parent`.
    fn tool_use(&mut self, spec: ToolSpec, parent: Option<String>) -> Value {
        let name = TOOLS[usize::from(spec.tool) % TOOLS.len()];
        let args = self.tool_args(name, spec.arg);
        let peer = self.peer.as_mut().expect("live peer");
        let existing = spec
            .reuse
            .then(|| pick_from(&peer.calls, spec.arg).map(|call| call.id.clone()))
            .flatten();
        let id = match existing {
            Some(id) => id,
            None => {
                let id = format!("call-{}", self.next_id);
                self.next_id += 1;
                let peer = self.peer.as_mut().expect("live peer");
                peer.calls.push(Call {
                    id: id.clone(),
                    name,
                    args: args.clone(),
                    parent,
                    done: false,
                });
                id
            }
        };
        json!({"type":"tool_use", "id":id, "name":name, "input":args})
    }

    fn tool_args(&self, name: &str, arg: u8) -> Value {
        let file = self.cwd().join(EDITED_FILE);
        match name {
            "Bash" => {
                json!({"command":format!("make {arg}"), "run_in_background":arg.is_multiple_of(2)})
            }
            "Read" | "Glob" => json!({"file_path":file, "pattern":"*"}),
            "Edit" => json!({"file_path":file, "old_string":"\ta := 1", "new_string":"\ta := 10"}),
            "Write" => json!({"file_path":file, "content":EDITED_AFTER}),
            "Agent" => json!({"description":format!("helper {arg}"), "prompt":"Report back",
            "run_in_background":arg.is_multiple_of(2)}),
            "AskUserQuestion" if !arg.is_multiple_of(4) => {
                json!({"questions":[{"question":"Which?",
            "header":"Pick", "multiSelect":arg.is_multiple_of(2), "options":[
                {"label":"Alpha", "description":"first"},
                {"label":"Beta", "description":"second"}]}]})
            }
            "ExitPlanMode" if !arg.is_multiple_of(4) => json!({"plan":"# Plan\n\nDo it."}),
            "TaskStop" => json!({"task_id":format!("shell-{arg}")}),
            "Monitor" => json!({"command":"tail -f log", "description":"watch"}),
            "SendMessage" => json!({"to":"helper", "message":"hi"}),
            "mcp__smelt__sim_tool" => json!({"text":"x"}),
            _ => json!({}),
        }
    }

    fn pick_call(&self, pick: u8, filter: impl Fn(&Call) -> bool) -> Option<usize> {
        let peer = self.peer.as_ref()?;
        let matching: Vec<usize> = (0..peer.calls.len())
            .filter(|&index| filter(&peer.calls[index]))
            .collect();
        pick_from(&matching, pick).copied()
    }

    fn pick_task(&self, pick: u8, filter: impl Fn(&Task) -> bool) -> Option<usize> {
        let peer = self.peer.as_ref()?;
        let matching: Vec<usize> = (0..peer.tasks.len())
            .filter(|&index| filter(&peer.tasks[index]))
            .collect();
        pick_from(&matching, pick).copied()
    }

    fn pick_task_by_id(&self, id: &str) -> Option<usize> {
        let peer = self.peer.as_ref()?;
        peer.tasks
            .iter()
            .position(|task| task.id == id && task.live)
    }

    async fn tool_result(&mut self, index: usize, outcome: u8) {
        let peer = self.peer.as_mut().expect("live peer");
        let call = &mut peer.calls[index];
        call.done = true;
        let (content, is_error) = match outcome % 4 {
            0 | 1 => ("done".to_owned(), false),
            2 => ("failed".to_owned(), true),
            _ => (
                "<tool_use_error>File has not been read yet</tool_use_error>".to_owned(),
                true,
            ),
        };
        let mut frame = json!({"type":"user", "parent_tool_use_id":call.parent,
        "message":{"content":[{"type":"tool_result", "tool_use_id":call.id,
            "content":content, "is_error":is_error}]}});
        if outcome % 4 == 1 {
            frame["tool_use_result"] = match call.name {
                "Agent" => json!({"status":"async_launched", "agentId":"helper",
                "content":[{"type":"text", "text":"launched"}]}),
                "Bash" => json!({"backgroundTaskId":"shell-bg", "stdout":""}),
                "Edit" | "Write" => json!({"filePath":call.args["file_path"],
                "structuredPatch":[], "originalFile":null}),
                _ => json!({"matches":["x"]}),
            };
        }
        self.send(frame).await;
    }

    async fn hook(&mut self, index: usize) {
        let peer = self.peer.as_ref().expect("live peer");
        let call = &peer.calls[index];
        let mut input = json!({"hook_event_name":"PreToolUse", "tool_name":call.name,
        "tool_input":call.args, "cwd":peer.cwd});
        if let Some(parent) = &call.parent {
            if let Some(task) = peer
                .tasks
                .iter()
                .find(|task| task.launch.as_ref() == Some(parent))
            {
                input["agent_id"] = json!(task.id);
            }
        }
        let request = json!({"subtype":"hook_callback", "callback_id":"smelt-permission",
        "tool_use_id":call.id, "input":input});
        self.control(request).await;
    }

    /// Sends smelt control request `request`, which waits on smelt's reply.
    async fn control(&mut self, request: Value) {
        let id = self.id("control");
        self.send(json!({"type":"control_request", "request_id":id, "request":request}))
            .await;
    }

    async fn result(&mut self, kind: u8) {
        let mut frame = match kind % 6 {
            0 | 1 => json!({"type":"result", "subtype":"success", "is_error":false,
            "session_id":NATIVE_SESSION, "result":"done", "total_cost_usd":0.01,
            "duration_api_ms":1200,
            "usage":{"input_tokens":5, "output_tokens":8, "cache_read_input_tokens":3}}),
            2 => json!({"type":"result", "subtype":"success", "is_error":true,
            "session_id":NATIVE_SESSION, "api_error_status":429, "result":"limit hit"}),
            3 => json!({"type":"result", "subtype":"error_during_execution", "is_error":true,
            "terminal_reason":"aborted_streaming", "session_id":NATIVE_SESSION}),
            4 => json!({"type":"result", "subtype":"error_during_execution", "is_error":true,
            "terminal_reason":"aborted_tools", "session_id":NATIVE_SESSION,
            "errors":["interrupted"]}),
            _ => json!({"type":"result", "subtype":"success", "is_error":false, "result":"done"}),
        };
        if kind % 6 == 1 {
            frame["modelUsage"] = json!({"sonnet":{"inputTokens":10, "outputTokens":20,
            "cacheReadInputTokens":3, "cacheCreationInputTokens":1}});
        }
        self.send(frame).await;
    }

    async fn compact(&mut self, phase: u8, tokens: u16) {
        let peer = self.peer.as_mut().expect("live peer");
        let status = |result: Option<&str>| {
            let mut frame = json!({"type":"system", "subtype":"status", "status":null,
            "session_id":NATIVE_SESSION});
            if let Some(result) = result {
                frame["compact_result"] = json!(result);
                if result == "failed" {
                    frame["compact_error"] = json!("Could not compact.");
                }
            }
            frame
        };
        match phase % 4 {
            0 => {
                peer.compacting = true;
                self.send(
                    json!({"type":"system", "subtype":"status", "status":"compacting",
                "session_id":NATIVE_SESSION}),
                )
                .await;
            }
            1 => {
                peer.compacting = false;
                self.send(status(None)).await;
            }
            2 => {
                peer.compacting = false;
                self.send(status(Some("failed"))).await;
            }
            _ => {
                peer.compacting = false;
                self.send(status(Some("success"))).await;
                self.send(json!({"type":"system", "subtype":"compact_boundary",
                "session_id":NATIVE_SESSION, "compact_metadata":{"trigger":"auto",
                    "pre_tokens":u64::from(tokens) * 10, "post_tokens":tokens}}))
                    .await;
            }
        }
    }

    async fn task_start(&mut self, agent: bool, pick: u8, background: bool, restart: bool) {
        let peer = self.peer.as_ref().expect("live peer");
        if restart {
            // A new run of an agent that keeps its ID.
            let Some(index) = self.pick_task(pick, |task| task.agent) else {
                return;
            };
            let peer = self.peer.as_mut().expect("live peer");
            let task = &mut peer.tasks[index];
            task.run += 1;
            task.live = true;
            task.tracked = true;
            task.reported = false;
            task.patched_terminal = false;
            let frame = json!({"type":"system", "subtype":"task_started", "task_id":task.id,
            "task_type":"local_agent", "tool_use_id":task.launch,
            "run_id":format!("run-{:03}", task.run), "is_backgrounded":task.background});
            self.send(frame).await;
            return;
        }
        let tool = if agent { "Agent" } else { "Bash" };
        let launches: Vec<(String, bool)> = peer
            .calls
            .iter()
            .filter(|call| call.name == tool)
            .map(|call| (call.id.clone(), call.parent.is_none()))
            .collect();
        let (launch, root_owned) = match pick_from(&launches, pick) {
            Some((id, root)) => (Some(id.clone()), *root),
            None => (None, true),
        };
        let id = self.id(if agent { "agent" } else { "shell" });
        let frame = json!({"type":"system", "subtype":"task_started", "task_id":id,
        "task_type":if agent { "local_agent" } else { "local_bash" },
        "tool_use_id":launch, "description":format!("task {id}"),
        "is_backgrounded":background, "run_id":"run-000"});
        let peer = self.peer.as_mut().expect("live peer");
        peer.tasks.push(Task {
            id,
            agent,
            launch,
            background,
            live: true,
            tracked: true,
            run: 0,
            patched_terminal: false,
            reported: false,
            root_owned,
        });
        self.send(frame).await;
    }

    async fn task_notify(&mut self, pick: u8, status: u8, waiting: u8) {
        if let Some(index) = self.pick_task(pick, |task| task.live) {
            self.notify(index, status, waiting).await;
        }
    }

    /// Claude Code reports that task `index` stopped.
    async fn notify(&mut self, index: usize, status: u8, waiting: u8) {
        let marker = self.marker("report");
        let peer = self.peer.as_mut().expect("live peer");
        let task = &mut peer.tasks[index];
        let status = ["completed", "failed", "killed", "stopped"][usize::from(status) % 4];
        let waiting = if status == "completed" {
            waiting % 4
        } else {
            0
        };
        let mut frame = json!({"type":"system", "subtype":"task_notification", "task_id":task.id,
        "tool_use_id":task.launch, "status":status, "output_file":"",
        "run_id":format!("run-{:03}", task.run), "usage":{"total_tokens":100}});
        match waiting {
            1 => {
                frame["waiting_on_agents"] = json!(true);
                frame["summary"] = json!(marker);
            }
            2 => {
                frame["summary_ends_in_waiting_note"] = json!(true);
                frame["summary"] = json!(format!("{marker}\nWaiting for its shell."));
            }
            _ => frame["summary"] = json!(marker),
        }
        if task.agent {
            // Each stop of a background run reports to the main agent once.
            if task.background
                && task.root_owned
                && task.tracked
                && !task.patched_terminal
                && !task.reported
                && waiting != 1
            {
                task.reported = true;
                self.expected.push(Expected {
                    marker,
                    what: "a background agent's report",
                });
            }
            if waiting == 0 {
                task.live = false;
            }
        } else {
            task.live = false;
            task.tracked = false;
        }
        self.send(frame).await;
    }

    async fn tasks_changed(&mut self, mask: u8) {
        let peer = self.peer.as_mut().expect("live peer");
        let mut listed = Vec::new();
        for (bit, task) in peer.tasks.iter_mut().enumerate() {
            if !task.live {
                continue;
            }
            if bit < 8 && mask & (1 << bit) != 0 {
                if !task.agent {
                    task.tracked = true;
                    task.background = true;
                }
                listed.push(json!({"task_id":task.id,
                "task_type":if task.agent { "local_agent" } else { "local_bash" },
                "description":"listed"}));
            } else if !task.agent && task.background {
                // smelt drops the shells the full list leaves out.
                task.tracked = false;
            }
        }
        self.send(json!({"type":"system", "subtype":"background_tasks_changed", "tasks":listed}))
            .await;
    }

    /// A frame of a child agent's transcript.
    async fn child(&mut self, pick: u8, kind: u8) {
        let Some(index) = self.pick_task(pick, |task| task.agent && task.launch.is_some()) else {
            return;
        };
        let peer = self.peer.as_ref().expect("live peer");
        let task = &peer.tasks[index];
        let (launch, agent_id) = (task.launch.clone().expect("launched"), task.id.clone());
        let frame = match kind % 3 {
            0 => json!({"type":"assistant", "uuid":self.id("child"), "parent_tool_use_id":launch,
            "agent_id":agent_id, "message":{"content":[{"type":"text", "text":"child work"}]}}),
            1 => {
                let block = self.tool_use(
                    ToolSpec {
                        tool: kind / 3,
                        arg: kind,
                        reuse: false,
                    },
                    Some(launch.clone()),
                );
                json!({"type":"assistant", "uuid":self.id("child"), "parent_tool_use_id":launch,
                "agent_id":agent_id, "message":{"content":[block]}})
            }
            _ => {
                let parent = Some(launch.clone());
                let Some(call) = self.pick_call(kind, |call| !call.done && call.parent == parent)
                else {
                    return;
                };
                self.tool_result(call, kind).await;
                return;
            }
        };
        self.send(frame).await;
    }

    // -- Settling ------------------------------------------------------------

    /// Claude Code finishes everything and the user answers everything,
    /// until the session settles. A settled session must hold nothing back.
    pub(super) async fn settle(&mut self) {
        for _ in 0..SETTLE_ROUNDS {
            for pending in std::mem::take(&mut self.pending) {
                self.resolve(pending, 0);
            }
            self.finish_work().await;
            self.quiesce().await;
            self.advance(SETTLE_STEP).await;
            self.quiesce().await;
            let peer_settled = self
                .peer
                .as_ref()
                .is_none_or(|peer| !peer.alive() || peer.outstanding().is_empty());
            if self.active.is_none() && self.pending.is_empty() && peer_settled {
                break;
            }
        }
        self.check_settled();
        self.handle.send(UiCommand::EndNativeSession);
        self.quiesce().await;
        assert!(
            self.state.is_none_or(|(active, _)| !active),
            "the ended session still reports a running process"
        );
    }

    /// A well-behaved Claude Code finishes what it works on.
    async fn finish_work(&mut self) {
        if self.live_peer().is_none() {
            return;
        }
        self.answer_init(true).await;
        let requests = std::mem::take(&mut self.peer.as_mut().expect("live peer").requests);
        for (id, request) in requests {
            self.reply(&id, &request, 0).await;
        }
        // A workspace change can request another move in response. Finish
        // the handshake before sending a result for the root prompt.
        self.quiesce().await;
        let Some(peer) = self.live_peer() else { return };
        if peer.move_request.is_some() {
            return;
        }
        if let Some(mut stream) = peer.stream.take() {
            while let Some((index, _)) = stream.open.pop() {
                self.send(json!({"type":"stream_event", "event":{"type":"content_block_stop", "index":index}}))
                .await;
            }
            self.send(json!({"type":"stream_event", "event":{"type":"message_stop"}}))
                .await;
        }
        let peer = self.peer.as_mut().expect("live peer");
        if peer.compacting {
            self.compact(1, 0).await;
        }
        // Calls whose permission is still asked wait for it.
        let peer = self.peer.as_ref().expect("live peer");
        let waiting = peer
            .own
            .iter()
            .any(|own| own.answers == 0 && !own.cancelled);
        if !waiting {
            while let Some(index) = self.pick_call(0, |call| !call.done) {
                self.tool_result(index, 0).await;
            }
        }
        while let Some(index) = self.pick_task(0, |task| task.live) {
            self.notify(index, 0, 0).await;
        }
        let peer = self.peer.as_mut().expect("live peer");
        if peer.tasks.iter().any(|task| task.background) {
            self.send(json!({"type":"system", "subtype":"background_tasks_changed", "tasks":[]}))
                .await;
        }
        let peer = self.peer.as_mut().expect("live peer");
        let inbox = std::mem::take(&mut peer.inbox);
        let worked = peer.busy || peer.interrupted || !inbox.is_empty();
        for message in inbox {
            self.take(message, 0).await;
        }
        if worked && !waiting {
            let uuid = self.id("message");
            self.send(
                json!({"type":"assistant", "uuid":uuid, "parent_tool_use_id":null,
            "message":{"id":uuid, "content":[{"type":"text", "text":"All done."}]}}),
            )
            .await;
            self.result(0).await;
        }
        // Task completion can wake an idle session without another prompt.
        if !waiting {
            self.send(json!({"type":"system", "subtype":"session_state_changed",
            "state":"idle", "sdk_host_only":true}))
                .await;
        }
    }
}
