//! One session as the editor shows it.

use super::editor::Editor;
use super::transcript::{changed, describe, text_content, Told};
use super::Served;
use protocol::feed::{Event, Mirror, Update, Wanted};
use serde_json::{json, Value};
use smelt_control::{
    Action, Afterwards, Approval, Ask, Client, ConfirmChoice, ControlError, Follow, Followed,
    Prompt, Receipt, SessionError, ToolRequest, ViewerPresence,
};
use smelt_jsonrpc::RpcError;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

const ALLOW: &str = "allow";
const ALLOW_ALWAYS: &str = "allow_always";
const REJECT: &str = "reject";

/// How long the session may take to show the end of a turn it reported.
const SHOWN: Duration = Duration::from_secs(5);

pub struct Thread {
    pub client: Client,
    shown: Arc<Shown>,
    _showing: AbortOnDropHandle<()>,
}

/// What the task that follows the session shares with the prompts.
struct Shown {
    session: String,
    client: Client,
    editor: Editor,
    viewer: ViewerPresence,
    told: Mutex<Told>,
    prompt: Mutex<Option<Running>>,
    /// The last turn of which the editor heard everything.
    finished: watch::Sender<Option<u64>>,
    /// Nobody follows the session any more.
    ended: CancellationToken,
}

/// The editor's own prompt.
struct Running {
    cancel: CancellationToken,
    /// Set once the session took it.
    receipt: Option<Receipt>,
    /// Held until the editor has the answer.
    answered: CancellationToken,
    /// The last error the session told, which explains why the turn fails.
    error: Option<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Thread {
    /// Follows the running session of `client`. Returns once the editor heard
    /// what it holds, if it wants to with `replay`.
    pub async fn open(client: Client, editor: Editor, replay: bool) -> Result<Arc<Self>, RpcError> {
        let client = client.as_user();
        let viewer = ViewerPresence::of(&client);
        let shown = Arc::new(Shown {
            session: client.session().to_owned(),
            client: client.clone(),
            editor,
            viewer: viewer.clone(),
            told: Mutex::default(),
            prompt: Mutex::default(),
            finished: watch::Sender::new(None),
            ended: CancellationToken::new(),
        });
        let (ready, opened) = oneshot::channel();
        let follow = client.show(viewer);
        let showing = tokio::spawn({
            let shown = shown.clone();
            async move {
                let _end = shown.ended.clone().drop_guard();
                shown.follow(follow, replay, ready).await;
            }
        });
        let thread = Arc::new(Self {
            client,
            shown,
            _showing: AbortOnDropHandle::new(showing),
        });
        let opened = opened.await;
        opened.map_err(|_| RpcError::internal("the session ended while it opened"))?;
        Ok(thread)
    }

    pub fn is_open(&self) -> bool {
        !self.shown.ended.is_cancelled()
    }

    /// The modes the user can pick, as ACP lists them.
    pub async fn modes(&self) -> Served {
        let failed = |error: SessionError| RpcError::internal(error.to_string());
        let modes = self.client.modes().await.map_err(failed)?;
        let modes = modes
            .iter()
            .map(|mode| json!({"id": mode.name, "name": mode.name}));
        let modes: Vec<_> = modes.collect();
        let status = self.client.status().await.map_err(failed)?;
        let current = status.report.session.mode;
        Ok(json!({"currentModeId": current, "availableModes": modes}))
    }

    /// Send `prompt`, and answer the request `id` once the editor heard all of
    /// its turn.
    pub async fn prompt(&self, id: &Value, prompt: Prompt) {
        let shown = &self.shown;
        let answered = CancellationToken::new();
        let _answered = answered.clone().drop_guard();
        let cancel = CancellationToken::new();
        let running = Running {
            cancel: cancel.clone(),
            receipt: None,
            answered,
            error: None,
        };
        let answer = if shown.begin(running) {
            self.answer(prompt, &cancel).await
        } else {
            Err(RpcError::invalid_params("a prompt is already running"))
        };
        shown.editor.respond(id, answer);
    }

    async fn answer(&self, prompt: Prompt, cancel: &CancellationToken) -> Served {
        let shown = &self.shown;
        lock(&shown.told).sent(prompt.text.clone());
        let result = match self.client.submit(prompt).await {
            Ok(receipt) => {
                if let Some(running) = lock(&shown.prompt).as_mut() {
                    running.receipt = Some(receipt.clone());
                }
                shown.settle(receipt, cancel).await
            }
            Err(error) => Err(error),
        };
        let turn = match &result {
            Ok(answer) => Some(answer.turn),
            Err(SessionError::Turn { turn, .. }) => Some(*turn),
            Err(_) => None,
        };
        if let Some(turn) = turn {
            let mut finished = shown.finished.subscribe();
            let told = finished.wait_for(|last| last.is_some_and(|last| last >= turn));
            tokio::select! {
                _ = tokio::time::timeout(SHOWN, told) => {}
                () = shown.ended.cancelled() => {}
            }
        }
        let running = lock(&shown.prompt).take();
        let cancelled = Some(protocol::ModelErrorKind::Cancelled);
        match result {
            Ok(_) => Ok(json!({"stopReason": "end_turn"})),
            Err(SessionError::Turn { pause, .. }) if pause.kind == cancelled => {
                Ok(json!({"stopReason": "cancelled"}))
            }
            Err(_) if cancel.is_cancelled() => Ok(json!({"stopReason": "cancelled"})),
            Err(error) => {
                let reason = running.and_then(|running| running.error);
                Err(RpcError::internal(
                    reason.unwrap_or_else(|| error.to_string()),
                ))
            }
        }
    }

    /// Stop the editor's prompt, or else whatever the session works on.
    pub async fn cancel(&self) {
        let prompt = lock(&self.shown.prompt)
            .as_ref()
            .map(|running| running.cancel.clone());
        match prompt {
            Some(cancel) => cancel.cancel(),
            None => drop(self.client.act(Action::Cancel).await),
        }
    }

    /// The editor closed. The session ends once it has nothing left to do.
    pub async fn leave(&self) {
        if self.is_open() {
            let viewer = self.shown.viewer.id.clone();
            let then = Afterwards::Finish;
            let _ = self.client.act(Action::Leave { viewer, then }).await;
        }
    }
}

impl Shown {
    /// Whether the editor had no other prompt that runs.
    fn begin(&self, running: Running) -> bool {
        let mut prompt = lock(&self.prompt);
        let free = prompt.is_none();
        prompt.get_or_insert(running);
        free
    }

    /// A turn ended. If it was the one of the editor's prompt, the editor gets
    /// the answer before it hears what comes next.
    async fn let_answer(&self) {
        let running = lock(&self.prompt).as_ref().and_then(|running| {
            let receipt = running.receipt.clone()?;
            Some((receipt, running.answered.clone()))
        });
        let Some((receipt, answered)) = running else {
            return;
        };
        if receipt.state().await.is_ok_and(|state| !state.pending()) {
            let _ = tokio::time::timeout(SHOWN, answered.cancelled()).await;
        }
    }

    /// How the submission ended, across restarts of the session.
    async fn settle(
        &self,
        receipt: Receipt,
        cancel: &CancellationToken,
    ) -> Result<smelt_control::TurnAnswer, SessionError> {
        let mut withdrawn = false;
        loop {
            tokio::select! {
                result = receipt.wait() => match result {
                    Err(SessionError::Control(
                        ControlError::Disconnected | ControlError::UnknownSession,
                    )) if !self.ended.is_cancelled() => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    result => return result,
                },
                () = cancel.cancelled(), if !withdrawn => {
                    withdrawn = receipt.cancel().await.is_ok();
                    if !withdrawn {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    async fn follow(
        self: &Arc<Self>,
        mut follow: Follow,
        replay: bool,
        ready: oneshot::Sender<()>,
    ) {
        let mut mirror = Mirror::default();
        let mut ready = Some(ready);
        // The page of earlier entries that was asked for.
        let mut reading = None;
        let mut mode = None;
        // What the editor is asked, by request.
        let mut asks = HashMap::new();
        loop {
            let mut update = match follow.next().await {
                Ok(Some(Followed::Update(update))) => update,
                Ok(Some(Followed::Answered(_) | Followed::Lost)) => continue,
                Ok(Some(Followed::Ended(ended))) if ended.restarts => continue,
                Ok(Some(Followed::Ended(_) | Followed::Moved(_)) | None) => return,
                Err(error) => {
                    self.tell(&format!("\nerror: {error}\n"));
                    return;
                }
            };
            let events = std::mem::take(&mut update.events);
            let news = News::of(&update);
            if mirror.apply(*update).is_err() {
                follow.handle().start_over();
                continue;
            }
            if ready.is_some() && replay {
                if reading.is_some() && !news.earlier && !news.reset {
                    continue;
                }
                // A page that cannot be read brings nothing, and leaves the rest.
                let more = mirror.earliest().filter(|first| reading != Some(*first));
                if let Some(first) = more {
                    reading = Some(first);
                    follow.handle().fetch(Wanted::Before(first));
                    continue;
                }
            }
            let mut updates = {
                let mut told = lock(&self.told);
                let mut changed = Some(&news.changed);
                if ready.is_some() && !replay {
                    told.know(&mirror);
                } else if ready.is_some() {
                    changed = None;
                } else if news.reset {
                    told.match_up(&mirror);
                    changed = None;
                }
                told.news(&mirror, changed)
            };
            let activity = mirror.part("status").map(|status| &status["activity"]);
            let finished = activity.and_then(|a| a["last_finished_turn"].as_u64());
            let ended = *self.finished.borrow() != finished;
            // The next turn may have begun already.
            let begun = ended && activity.is_some_and(|a| a["turn"].is_u64());
            let next = updates
                .iter()
                .rposition(|update| begun && update["sessionUpdate"] == "user_message_chunk");
            let next = updates.split_off(next.unwrap_or(updates.len()));
            self.update(updates);
            for event in &events {
                self.notice(event);
            }
            if ended {
                self.finished.send_replace(finished);
                self.let_answer().await;
            }
            self.update(next);
            if let Some(now) = mirror
                .part("status")
                .and_then(|s| s["session"]["mode"].as_str())
            {
                if mode.as_deref().is_some_and(|mode| mode != now) {
                    let update =
                        json!({"sessionUpdate": "current_mode_update", "currentModeId": now});
                    self.editor.update(&self.session, update);
                }
                mode = Some(now.to_owned());
            }
            if news.requests {
                self.ask(&mirror, &mut asks);
            }
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
        }
    }

    fn update(&self, updates: Vec<Value>) {
        for update in updates {
            self.editor.update(&self.session, update);
        }
    }

    fn tell(&self, text: &str) {
        self.editor
            .chunk(&self.session, "agent_message_chunk", text);
    }

    /// Shows a warning or an error, unless it is the end of the editor's own
    /// prompt, which tells it.
    fn notice(&self, event: &Event) {
        if event.name != "notice" {
            return;
        }
        let body = event.payload["body"].as_str().unwrap_or_default();
        match event.payload["kind"].as_str() {
            Some("error") => {
                if let Some(running) = lock(&self.prompt).as_mut() {
                    running.error = Some(body.to_owned());
                    return;
                }
                self.tell(&format!("\nerror: {body}\n"));
            }
            Some("warning") => self.tell(&format!("\nwarning: {body}\n")),
            _ => {}
        }
    }

    /// Asks the editor what the session newly waits for, and stops asking what
    /// it no longer does.
    fn ask(self: &Arc<Self>, mirror: &Mirror, asks: &mut HashMap<String, AbortOnDropHandle<()>>) {
        let requests = mirror.part("requests").cloned().unwrap_or_default();
        let requests: Vec<Ask> = serde_json::from_value(requests).unwrap_or_default();
        asks.retain(|id, _| requests.iter().any(|ask| ask.request() == id));
        for ask in requests {
            let id = ask.request().to_owned();
            asks.entry(id).or_insert_with(|| {
                let shown = self.clone();
                AbortOnDropHandle::new(tokio::spawn(async move { shown.settle_ask(ask).await }))
            });
        }
    }

    async fn settle_ask(&self, ask: Ask) {
        let (request, answer) = match ask {
            Ask::Tool { request, call } => (request, json!(self.approval(&call).await)),
            Ask::Question {
                request,
                name,
                data,
            } => match self.question(&request, &name, &data).await {
                Some(answer) => (request, answer),
                None => {
                    return self.tell(&format!(
                        "\nsmelt asks something this editor cannot show. Answer it with `smelt --resume {}`.\n",
                        self.session
                    ))
                }
            },
            // Its approver decides.
            Ask::Change { .. } => return,
        };
        // It may be settled elsewhere by now.
        let _ = self.client.act(Action::Answer { request, answer }).await;
    }

    async fn approval(&self, call: &ToolRequest) -> Approval {
        let id = lock(&self.told).name(&call.call_id).to_owned();
        let mut shown = describe(&id, &call.tool, &json!(call.args));
        shown.insert("status".into(), "pending".into());
        let options = json!([
            {"optionId": ALLOW, "name": "Allow", "kind": "allow_once"},
            {"optionId": ALLOW_ALWAYS, "name": "Always allow", "kind": "allow_always"},
            {"optionId": REJECT, "name": "Reject", "kind": "reject_once"},
        ]);
        let picked = self.editor.pick(&self.session, shown.into(), options);
        let choice = match picked.await.as_deref() {
            Some(ALLOW) => ConfirmChoice::Yes,
            Some(ALLOW_ALWAYS) => ConfirmChoice::Session,
            _ => return Approval::denied("the user rejected this call"),
        };
        Approval {
            choice,
            message: None,
        }
    }

    /// The answer to a question of a kind that a list of choices can show.
    async fn question(&self, request: &str, name: &str, data: &Value) -> Option<Value> {
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        let pick = |title: &str, text: &str, items: Vec<Value>| {
            let options = items.iter().enumerate().map(|(index, item)| {
                let label = item["label"].as_str().unwrap_or_default();
                let name = match item["description"].as_str() {
                    Some(description) => format!("{label} - {description}"),
                    None => label.to_owned(),
                };
                json!({"optionId": index.to_string(), "name": name, "kind": "allow_once"})
            });
            let mut options: Vec<_> = options.collect();
            options.push(json!({"optionId": REJECT, "name": "Dismiss", "kind": "reject_once"}));
            let call = json!({
                "toolCallId": request,
                "title": title,
                "kind": "other",
                "status": "pending",
                "content": text_content(text),
            });
            async move {
                let picked = self.editor.pick(&self.session, call, json!(options));
                let index: usize = picked.await?.parse().ok()?;
                items.into_iter().nth(index)
            }
        };
        match name {
            "ask_user_question" => {
                let mut answers = Vec::new();
                for question in list(&data["questions"]) {
                    let title = question["question"].as_str().unwrap_or_default();
                    let Some(item) = pick(title, "", list(&question["options"])).await else {
                        return Some(Value::Null);
                    };
                    answers.push(json!({"selected": [item["label"]]}));
                }
                Some(json!(answers))
            }
            "plan" => {
                let title = data["title"].as_str().unwrap_or("plan");
                let plan = data["plan"].as_str().unwrap_or_default();
                let items = vec![
                    json!({"label": "Approve", "description": "implement in read mode", "action": "approve"}),
                    json!({"label": "Approve and apply", "description": "implement in write mode", "action": "apply"}),
                    json!({"label": "Save draft", "description": "keep planning", "action": "draft"}),
                ];
                let picked = pick(title, plan, items).await;
                Some(picked.map_or(
                    Value::Null,
                    |item| json!({"action": item["action"], "plan": plan}),
                ))
            }
            "choice" => {
                let title = data["title"].as_str().unwrap_or_default();
                let picked = pick(title, "", list(&data["items"])).await;
                Some(picked.map_or(Value::Null, |item| item["action"].clone()))
            }
            _ => None,
        }
    }
}

/// What an update is about, before it is applied.
struct News {
    reset: bool,
    /// It brought the entries that were asked for.
    earlier: bool,
    requests: bool,
    /// The entries that changed.
    changed: std::collections::HashSet<u64>,
}

impl News {
    fn of(update: &Update) -> Self {
        let changes = update.transcript.iter().flat_map(|t| &t.changes);
        Self {
            reset: update.reset,
            earlier: update.page.is_some(),
            requests: update.parts.contains_key("requests"),
            changed: changes.map(changed).collect(),
        }
    }
}
