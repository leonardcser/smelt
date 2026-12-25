//! Typed reactive signal registry with deferred subscriber notification.
//!
//! Each signal is an `Rc<dyn Any>` slot of one [`SignalKind`]: state signals retain a current
//! value and are written with `set_dyn`; event signals retain nothing and are written with
//! `emit_dyn`. Each write path refuses the other kind. Writes queue subscribers for
//! firing after the `&mut Signals` borrow releases, so subscriber bodies can re-enter `Signals`
//! freely. Lua signals
//! store an `mlua::RegistryKey`; Rust-typed signals use a per-`TypeId` `LuaProjector` to convert to
//! `mlua::Value` at drain time.

mod session;

use std::any::{Any, TypeId};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use protocol::{TokenUsage, TurnMeta};

use crate::lua::LuaHandle;

/// Value for Lua-originated signals. Stored as a stable `mlua::RegistryKey` so it survives GC.
/// The key belongs to the VM of Lua `generation`, and no other VM can read it.
pub(crate) struct LuaSignalValue {
    pub(crate) key: mlua::RegistryKey,
    pub(crate) generation: u64,
}

/// Converter from a stored signal value (`&dyn Any`) to a Lua value, keyed by `TypeId`.
pub(crate) type LuaProjector = Box<dyn Fn(&dyn Any, &mlua::Lua) -> mlua::Value>;

/// Stable id returned by `subscribe_kind` and consumed by `unsubscribe`.
pub(crate) type SubscriptionId = u64;

#[derive(Clone)]
pub enum SubscriberKind {
    /// Lua function stashed in the registry; projected at fire time via the per-`TypeId` projector.
    Lua(Rc<LuaHandle>),
}

struct Subscriber {
    id: SubscriptionId,
    generation: u64,
    kind: SubscriberKind,
}

/// How a signal is written and observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    /// Durable state where the current value is meaningful.
    State,
    /// Occurrence-shaped signal with no current value; subscribers only see future payloads.
    Event,
}

struct Slot {
    kind: SignalKind,
    value: Rc<dyn Any>,
    subscribers: Vec<Subscriber>,
    persistent: bool,
    /// The session writes it, and every UI that shows the session has a copy.
    of_session: bool,
    /// Initial value each declaring Lua generation passed, keyed by generation.
    lua_initials: HashMap<u64, Rc<dyn Any>>,
}

/// One queued callback inside a `PendingFire`.
pub struct PendingCallback {
    pub kind: SubscriberKind,
    pub controlled: bool,
    generation: u64,
}

/// One queued notification: value snapshot, optional previous value, and subscriber callbacks.
/// Fired in registration order after the `&mut Signals` borrow releases.
pub struct PendingFire {
    pub name: String,
    pub value: Rc<dyn Any>,
    pub prev: Option<Rc<dyn Any>>,
    pub callbacks: VecDeque<PendingCallback>,
}

pub struct Signals {
    slots: HashMap<String, Slot>,
    pending: VecDeque<PendingFire>,
    next_id: SubscriptionId,
    lua_projectors: HashMap<TypeId, LuaProjector>,
    side: session::Side,
}

impl Default for Signals {
    fn default() -> Self {
        Self::new()
    }
}

impl Signals {
    pub(crate) fn new() -> Self {
        let mut s = Self {
            slots: HashMap::new(),
            pending: VecDeque::new(),
            next_id: 0,
            lua_projectors: HashMap::new(),
            side: Default::default(),
        };
        s.register_lua_projector::<LuaSignalValue, _>(|v, lua| {
            lua.registry_value::<mlua::Value>(&v.key)
                .unwrap_or(mlua::Value::Nil)
        });
        s.register_lua_projector::<serde_json::Value, _>(|v, lua| match v {
            serde_json::Value::Null => mlua::Value::Nil,
            v => crate::lua::value::from_json(lua, v).unwrap_or(mlua::Value::Nil),
        });
        s
    }

    /// Headless config runs before the runtime can supply built-in values.
    /// Declare their names so kind checks and subscriptions work at load time.
    pub(crate) fn for_declarations() -> Self {
        let mut signals = Self::new();
        for name in builtin_state_names() {
            signals.declare(name, ());
        }
        for name in builtin_event_names() {
            signals.declare_event(name);
        }
        signals
    }

    /// Install declarations before the first live subscriber, retaining the
    /// IDs held by Lua registration handles and the host's built-in values.
    pub(crate) fn install_declarations(&mut self, declarations: Self) {
        debug_assert_eq!(self.next_id, 0);
        self.next_id = declarations.next_id;
        for (name, slot) in declarations.slots {
            if let Some(builtin) = self.slots.get_mut(&name) {
                builtin.subscribers.extend(slot.subscribers);
            } else {
                self.slots.insert(name, slot);
            }
        }
    }

    fn register_lua_projector<T, F>(&mut self, project: F)
    where
        T: Any + 'static,
        F: Fn(&T, &mlua::Lua) -> mlua::Value + 'static,
    {
        let wrapper: LuaProjector = Box::new(move |any, lua| match any.downcast_ref::<T>() {
            Some(v) => project(v, lua),
            None => mlua::Value::Nil,
        });
        self.lua_projectors.insert(TypeId::of::<T>(), wrapper);
    }

    /// Return the typed value at `name`, if the signal exists with that exact type.
    pub fn get<T: Any + Clone + 'static>(&self, name: &str) -> Option<T> {
        self.slots
            .get(name)
            .and_then(|slot| slot.value.downcast_ref::<T>().cloned())
    }

    /// Project the signal at `name` to a Lua value. Returns `Nil` when undeclared or no projector.
    #[cfg(test)]
    pub(crate) fn get_lua(&self, name: &str, lua: &mlua::Lua) -> mlua::Value {
        let Some(slot) = self.slots.get(name) else {
            return mlua::Value::Nil;
        };
        self.project_to_lua(&*slot.value, lua)
    }

    /// Project the state signal at `name` to a Lua value for the VM of Lua `generation`.
    /// Returns `Nil` when undeclared, or the actual kind when `name` is not a state signal.
    /// A value another generation's VM holds reads as the initial value `generation`
    /// declared: a candidate sees its own declaration until it commits.
    pub(crate) fn get_state_lua(
        &self,
        name: &str,
        lua: &mlua::Lua,
        generation: u64,
    ) -> Result<mlua::Value, SignalKind> {
        let Some(slot) = self.slots.get(name) else {
            return Ok(mlua::Value::Nil);
        };
        if slot.kind != SignalKind::State {
            return Err(slot.kind);
        }
        let foreign = slot
            .value
            .downcast_ref::<LuaSignalValue>()
            .is_some_and(|value| value.generation != generation);
        let value = if foreign {
            match slot.lua_initials.get(&generation) {
                Some(initial) => initial,
                None => return Ok(mlua::Value::Nil),
            }
        } else {
            &slot.value
        };
        Ok(self.project_to_lua(&**value, lua))
    }

    pub fn project_to_lua(&self, value: &dyn Any, lua: &mlua::Lua) -> mlua::Value {
        let tid = (*value).type_id();
        match self.lua_projectors.get(&tid) {
            Some(p) => p(value, lua),
            None => mlua::Value::Nil,
        }
    }

    /// Kind of the signal at `name`, or `None` when undeclared.
    pub(crate) fn kind(&self, name: &str) -> Option<SignalKind> {
        self.slots.get(name).map(|slot| slot.kind)
    }

    /// Declare or reset a state signal. Re-declaration resets the value and drops all subscribers.
    pub(crate) fn declare<T: Any + 'static>(&mut self, name: impl Into<String>, initial: T) {
        let name = name.into();
        let of_session = builtin_of_session(&name);
        self.slots.insert(
            name,
            Slot {
                kind: SignalKind::State,
                value: Rc::new(initial),
                subscribers: Vec::new(),
                persistent: true,
                of_session,
                lua_initials: HashMap::new(),
            },
        );
    }

    /// Declare or reset an event signal. Re-declaration drops all subscribers.
    pub(crate) fn declare_event(&mut self, name: impl Into<String>) {
        let name = name.into();
        let of_session = builtin_of_session(&name);
        self.slots.insert(
            name,
            Slot {
                kind: SignalKind::Event,
                value: Rc::new(EventStub),
                subscribers: Vec::new(),
                persistent: true,
                of_session,
                lua_initials: HashMap::new(),
            },
        );
    }

    pub(crate) fn declare_if_missing_for_generation<T: Any + 'static>(
        &mut self,
        name: impl Into<String>,
        kind: SignalKind,
        initial: T,
        generation: u64,
    ) {
        let initial: Rc<dyn Any> = Rc::new(initial);
        let slot = self.slots.entry(name.into()).or_insert_with(|| Slot {
            kind,
            value: Rc::clone(&initial),
            subscribers: Vec::new(),
            persistent: false,
            of_session: false,
            lua_initials: HashMap::new(),
        });
        if !slot.persistent {
            slot.lua_initials.insert(generation, initial);
        }
    }

    fn direct_callbacks(subscribers: &[Subscriber]) -> VecDeque<PendingCallback> {
        subscribers
            .iter()
            .map(|s| PendingCallback {
                kind: s.kind.clone(),
                controlled: crate::lua::controlled(),
                generation: s.generation,
            })
            .collect()
    }

    /// Overwrite a state signal and queue subscribers. Returns `false` when `name` is undeclared
    /// or is an event, which is a caller bug and trips a debug assertion.
    /// The signals of a session elsewhere keep what that session sent.
    pub fn set_dyn(&mut self, name: &str, value: Rc<dyn Any>) -> bool {
        self.is_copy(name) || self.write_state(name, value)
    }

    fn write_state(&mut self, name: &str, value: Rc<dyn Any>) -> bool {
        let (prev, snapshot, direct) = {
            let Some(slot) = self.slots.get_mut(name) else {
                return false;
            };
            debug_assert!(
                slot.kind == SignalKind::State,
                "set_dyn on event `{name}`; use emit_dyn"
            );
            if slot.kind != SignalKind::State {
                return false;
            }
            let prev = std::mem::replace(&mut slot.value, value);
            let snapshot = Rc::clone(&slot.value);
            (prev, snapshot, Self::direct_callbacks(&slot.subscribers))
        };
        let callbacks = direct;
        if callbacks.is_empty() {
            return true;
        }
        self.pending.push_back(PendingFire {
            name: name.to_string(),
            value: snapshot,
            prev: Some(prev),
            callbacks,
        });
        true
    }

    /// Queue an occurrence of an event signal. Returns `false` when `name` is undeclared or is
    /// state, which is a caller bug and trips a debug assertion.
    pub fn emit_dyn(&mut self, name: &str, payload: Rc<dyn Any>) -> bool {
        let Some(slot) = self.slots.get(name) else {
            return false;
        };
        debug_assert!(
            slot.kind == SignalKind::Event,
            "emit_dyn on state signal `{name}`; use set_dyn"
        );
        if slot.kind != SignalKind::Event {
            return false;
        }
        if slot.of_session {
            self.side.occurred(name, &payload);
        }
        let callbacks = Self::direct_callbacks(&slot.subscribers);
        if callbacks.is_empty() {
            return true;
        }
        self.pending.push_back(PendingFire {
            name: name.to_string(),
            value: payload,
            prev: None,
            callbacks,
        });
        true
    }

    /// An occurrence of event `name` for the subscribers of Lua `generation`
    /// only, returned instead of queued so the host runs it at an exact point.
    /// Returns `None` when nothing of `generation` listens.
    pub fn emit_now(
        &self,
        name: &str,
        payload: Rc<dyn Any>,
        generation: u64,
    ) -> Option<PendingFire> {
        let slot = self.slots.get(name)?;
        debug_assert!(
            slot.kind == SignalKind::Event,
            "emit_now on state signal `{name}`"
        );
        let mut callbacks = Self::direct_callbacks(&slot.subscribers);
        callbacks.retain(|callback| callback.generation == generation);
        (!callbacks.is_empty()).then(|| PendingFire {
            name: name.to_string(),
            value: payload,
            prev: None,
            callbacks,
        })
    }

    /// Subscribe to `name`. Returns `None` when the signal is undeclared.
    #[cfg(test)]
    pub(crate) fn subscribe_kind(
        &mut self,
        name: &str,
        kind: SubscriberKind,
    ) -> Option<SubscriptionId> {
        self.subscribe_kind_for_generation(name, kind, 0)
    }

    pub(crate) fn subscribe_kind_for_generation(
        &mut self,
        name: &str,
        kind: SubscriberKind,
        generation: u64,
    ) -> Option<SubscriptionId> {
        let slot = self.slots.get_mut(name)?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        slot.subscribers.push(Subscriber {
            id,
            generation,
            kind,
        });
        Some(id)
    }

    /// Remove a subscriber. Returns `false` when the signal is undeclared or `id` is unknown.
    pub(crate) fn unsubscribe(&mut self, name: &str, id: SubscriptionId) -> bool {
        let Some(slot) = self.slots.get_mut(name) else {
            return false;
        };
        let Some(idx) = slot.subscribers.iter().position(|s| s.id == id) else {
            return false;
        };
        slot.subscribers.remove(idx);
        true
    }

    pub fn drain_pending(&mut self) -> Vec<PendingFire> {
        self.pending.drain(..).collect()
    }

    /// Take one callback without dropping or reordering the remaining notifications.
    pub fn pop_pending_callback(&mut self) -> Option<PendingFire> {
        let fire = self.pending.front_mut()?;
        let callback = fire.callbacks.pop_front()?;
        let result = PendingFire {
            name: fire.name.clone(),
            value: Rc::clone(&fire.value),
            prev: fire.prev.clone(),
            callbacks: VecDeque::from([callback]),
        };
        if fire.callbacks.is_empty() {
            self.pending.pop_front();
        }
        Some(result)
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.slots.keys().map(String::as_str)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.slots.contains_key(name)
    }

    /// Whether any subscriber listens to `name`.
    pub fn has_subscribers(&self, name: &str) -> bool {
        self.slots
            .get(name)
            .is_some_and(|slot| !slot.subscribers.is_empty())
    }

    /// Retire only subscriptions owned by one Lua generation.
    pub fn clear_lua_generation(&mut self, generation: u64) {
        for slot in self.slots.values_mut() {
            slot.subscribers
                .retain(|subscriber| subscriber.generation != generation);
            slot.lua_initials.remove(&generation);
            let owned_by_generation = slot
                .value
                .downcast_ref::<LuaSignalValue>()
                .is_some_and(|value| value.generation == generation);
            if owned_by_generation {
                if let Some((_, initial)) = slot.lua_initials.iter().max_by_key(|(id, _)| **id) {
                    slot.value = Rc::clone(initial);
                }
            }
        }
        self.slots
            .retain(|_, slot| slot.persistent || !slot.lua_initials.is_empty());
        for fire in &mut self.pending {
            fire.callbacks
                .retain(|callback| callback.generation != generation);
        }
        self.pending.retain(|fire| !fire.callbacks.is_empty());
    }

    /// Publish `value` only when it differs from the current slot. Skips subscribers on no-op writes.
    pub fn publish_if_changed<T>(&mut self, name: &str, value: T) -> bool
    where
        T: PartialEq + Any + 'static,
    {
        let Some(slot) = self.slots.get(name) else {
            return false;
        };
        if let Some(cur) = slot.value.downcast_ref::<T>() {
            if *cur == value {
                return false;
            }
        }
        self.set_dyn(name, Rc::new(value))
    }
}

/// Seed values for stateful built-in signals, so plugins read correct state at startup.
pub(crate) struct SignalSeeds {
    pub(crate) vim_mode: String,
    pub(crate) mode: String,
    pub(crate) model: Option<String>,
    pub(crate) reasoning: String,
    pub(crate) cwd: String,
    pub(crate) session_title: String,
    pub(crate) branch: String,
    pub(crate) settings: crate::config::ResolvedSettings,
}

/// Placeholder for event-shaped signals before the first typed payload is published. Projects to `nil`.
#[derive(Debug, Default, Clone, Copy)]
pub struct EventStub;

/// Payload for the `ready` and `unload` events of a Lua generation. `kind`
/// says why it fires; `reason` says why the process exits, on `unload` at
/// exit only.
#[derive(Debug, Clone, Copy)]
pub struct GenerationEvent {
    pub kind: &'static str,
    pub reason: Option<&'static str>,
}

/// Payload for the `turn_error` signal.
#[derive(Debug, Default, Clone)]
pub struct TurnError {
    pub message: String,
}

/// Payload for the `confirm_resolved` signal. `decision` is the resolved
/// `ConfirmChoice`: `"yes"`, `"no"` or `"session"`.
#[derive(Debug, Clone)]
pub struct ConfirmResolved {
    pub handle_id: u64,
    pub decision: String,
}

/// Payload for the `history` signal. `kind` identifies the published history operation.
#[derive(Debug, Clone)]
pub struct HistoryDelta {
    pub kind: String,
    pub count: usize,
}

/// Payload for the `turn_end` signal. `cancelled` is `true` for cancel/error legs.
#[derive(Debug, Clone)]
pub struct TurnEnd {
    pub cancelled: bool,
    pub continuation_token: Option<u64>,
    pub error_kind: Option<String>,
    pub retry_at_ms: Option<u64>,
}

/// Payload for the `tool_start` signal.
#[derive(Debug, Clone)]
pub struct ToolStart {
    pub tool: String,
    pub args: ToolArgs,
}

/// The arguments of a tool call, shared by its start and end events.
pub type ToolArgs = std::sync::Arc<std::collections::HashMap<String, serde_json::Value>>;

/// A message accepted from the prompt, before any post-submit edits.
#[derive(Debug, Clone, Copy)]
pub struct PromptSubmit {
    pub kind: &'static str,
    pub empty: bool,
    pub modal: bool,
}

/// The same identity accompanies both a failure and its recovery.
#[derive(Debug)]
pub enum NotificationOperation {
    CwdChange,
    SessionLoad,
    SessionPersistence(String),
    TurnStart,
    ModelCredentials,
    /// Of a UI to the session that it shows.
    SessionConnection,
}

#[derive(Debug)]
pub enum NotificationScope {
    Application,
    Workspace,
    Transient,
    Session(String),
    Turn,
    Operation(NotificationOperation),
}

/// Lifecycle boundaries, not instructions about which visible notice to hide.
#[derive(Debug)]
pub enum NoticeInvalidation {
    Workspace,
    SessionLoading,
    Session,
    Turn,
    Operation(NotificationOperation),
}

impl NotificationOperation {
    fn project(&self, t: &mlua::Table) {
        let operation = match self {
            Self::CwdChange => "cwd_change",
            Self::SessionLoad => "session_load",
            Self::SessionPersistence(id) => {
                let _ = t.set("session_id", id.as_str());
                "session_persistence"
            }
            Self::TurnStart => "turn_start",
            Self::ModelCredentials => "model_credentials",
            Self::SessionConnection => "session_connection",
        };
        let _ = t.set("scope", "operation");
        let _ = t.set("operation", operation);
    }
}

impl NotificationScope {
    fn project(&self, t: &mlua::Table) {
        let scope = match self {
            Self::Application => "application",
            Self::Workspace => return NoticeInvalidation::Workspace.project(t),
            Self::Transient => "transient",
            Self::Session(id) => {
                let _ = t.set("session_id", id.as_str());
                return NoticeInvalidation::Session.project(t);
            }
            Self::Turn => return NoticeInvalidation::Turn.project(t),
            Self::Operation(op) => return op.project(t),
        };
        let _ = t.set("scope", scope);
    }
}

impl NoticeInvalidation {
    fn project(&self, t: &mlua::Table) {
        let scope = match self {
            Self::Workspace => "workspace",
            Self::SessionLoading => "session_loading",
            Self::Session => "session",
            Self::Turn => "turn",
            Self::Operation(op) => return op.project(t),
        };
        let _ = t.set("scope", scope);
    }
}

/// One delivery, independent of consecutive repeats folded by the message log.
#[derive(Debug)]
pub struct NoticeEvent {
    pub notice: crate::messages::Notice,
    pub sticky: bool,
    pub scope: NotificationScope,
}

/// Payload for the `split_resized` event. `size` is the preferred split size
/// as `split:size()` returns it: integer cells or a `ratio:N/M` string.
#[derive(Debug, Clone)]
pub struct SplitResized {
    pub key: String,
    pub size: serde_json::Value,
}

/// Payload for the `cwd_changed` event.
#[derive(Debug, Clone)]
pub struct CwdChanged {
    pub cwd: String,
    pub root: String,
    pub previous_root: String,
    /// `"move" | "restore" | "rename"`.
    pub cause: &'static str,
}

/// Payload for the `tool_end` signal. `elapsed_ms` is `None` when not timed.
#[derive(Debug, Clone)]
pub struct ToolEnd {
    pub tool: String,
    pub args: ToolArgs,
    pub is_error: bool,
    pub elapsed_ms: Option<u64>,
}

/// Payload for the `confirm_requested` signal. Full snapshot the Lua dialog reads.
#[derive(Debug, Clone, Default)]
pub struct ConfirmRequested {
    pub handle_id: u64,
    pub call: std::sync::Arc<protocol::ask::ToolRequest>,
}

impl ConfirmRequested {
    /// Both observers and the opener see independent copies of this snapshot.
    pub fn to_lua(&self, lua: &mlua::Lua) -> mlua::Result<mlua::Table> {
        let call = &self.call;
        let t = lua.create_table()?;
        t.set("handle_id", self.handle_id)?;
        t.set("tool_name", call.tool.as_str())?;
        t.set(
            "summary",
            crate::lua::styled_lines_to_lua(lua, &call.summary)?,
        )?;
        t.set("access", call.access.as_str())?;
        t.set("path", call.path.as_deref())?;
        t.set("intent", call.intent.as_deref())?;
        t.set("protected", call.protected)?;
        t.set("scope", call.scope.as_deref())?;
        let args = lua.create_table()?;
        for (key, value) in &call.args {
            args.set(key.as_str(), crate::lua::value::from_json(lua, value)?)?;
        }
        t.set("args", args)?;
        Ok(t)
    }
}

/// Single entry in the `work_busy` signal payload. One per live
/// `smelt.work.busy` token, projected newest-last as
/// `{ id, label }` Lua tables. `id` is the monotonic token id returned
/// by `push`; plugins compare it across ticks to spot specific tokens.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkBusyEntry {
    pub id: u64,
    pub label: String,
}

/// The image at the painted prompt caret and its zero-based screen cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentPosition {
    pub key: u64,
    pub row: u16,
    pub col: u16,
    pub screen: (u16, u16),
}

/// Payload for the `cursor_pos` signal. Tracks the focused window's
/// cursor for the statusline position pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorPos {
    pub line: u32,
    pub col: u32,
    pub scroll_pct: u8,
}

/// Payload for the `viewport_pos` signal. Tracks the focused window's scroll
/// position through the full scrollable row extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViewportPos {
    pub scroll_pct: u8,
}

/// Payload for the `stream_delta` signal. Emitted for every streaming
/// chunk arriving from the provider - text, thinking, and tool-call
/// argument JSON fragments. Use `bytes` for cheap counters (live TPS);
/// `text` carries the raw delta. For `kind == "tool_args"`, `call_id`
/// and `tool_name` identify which tool call the fragment belongs to.
#[derive(Debug, Clone)]
pub struct StreamDelta {
    /// `"text" | "thinking" | "tool_args"`.
    pub kind: String,
    /// UTF-8 byte length of the delta.
    pub bytes: usize,
    /// Raw delta bytes.
    pub text: String,
    /// `call_id` of the tool call this fragment belongs to. Populated
    /// only when `kind == "tool_args"`.
    pub call_id: Option<String>,
    /// `tool_name` of the tool call this fragment belongs to. Populated
    /// only when `kind == "tool_args"`.
    pub tool_name: Option<String>,
}

/// Built-in signals declared by `build_with_builtins`. This is the source of
/// truth for generated `smelt.signal.Name` and `smelt.events.Name` autocomplete.
pub struct BuiltinSignal {
    pub name: &'static str,
    pub kind: SignalKind,
    /// What it tells comes from the session, wherever that runs.
    of_session: bool,
}

const fn builtin(name: &'static str, kind: SignalKind, of_session: bool) -> BuiltinSignal {
    BuiltinSignal {
        name,
        kind,
        of_session,
    }
}

const fn state(name: &'static str) -> BuiltinSignal {
    builtin(name, SignalKind::State, false)
}

const fn event(name: &'static str) -> BuiltinSignal {
    builtin(name, SignalKind::Event, false)
}

const fn session_state(name: &'static str) -> BuiltinSignal {
    builtin(name, SignalKind::State, true)
}

const fn session_event(name: &'static str) -> BuiltinSignal {
    builtin(name, SignalKind::Event, true)
}

fn builtin_of_session(name: &str) -> bool {
    BUILTIN_SIGNALS
        .iter()
        .any(|signal| signal.name == name && signal.of_session)
}

pub const BUILTIN_SIGNALS: &[BuiltinSignal] = &[
    session_state("agent_status"),
    session_state("auto_continue_status"),
    session_event("block_done"),
    session_state("branch"),
    event("cmd_post"),
    event("cmd_pre"),
    state("confirm_requested"),
    event("confirm_resolved"),
    state("cursor_pos"),
    state("cwd"),
    session_state("cwd_branch"),
    session_event("cwd_changed"),
    session_state("cwd_managed_worktree"),
    session_state("cwd_project"),
    session_state("cwd_root"),
    session_state("cwd_worktree"),
    session_state("cwd_worktree_path"),
    state("docked_dialog"),
    state("fast_mode"),
    session_event("history"),
    session_state("history_epoch"),
    event("input_activity"),
    state("input_epoch"),
    session_event("input_submit"),
    state("keymap_pending"),
    state("mode"),
    state("mode_pending"),
    state("model"),
    session_event("notice"),
    session_event("notice_invalidated"),
    state("pending_interaction"),
    state("prompt_attachment"),
    state("prompt_queue_revision"),
    state("prompt_resize_active"),
    state("prompt_stashed"),
    event("prompt_submit"),
    event("ready"),
    state("reasoning"),
    state("reasoning_pending"),
    session_event("reload"),
    session_state("running_agents"),
    session_state("running_procs"),
    event("session_ended"),
    state("session_epoch"),
    event("session_started"),
    state("session_slug"),
    state("session_title"),
    event("split_resized"),
    event("stream_delta"),
    session_event("stream_phase"),
    state("task_label"),
    state("terminal_focused"),
    session_state("tokens_used"),
    session_event("tool_end"),
    session_event("tool_start"),
    state("tps"),
    session_event("turn_complete"),
    session_event("turn_end"),
    session_event("turn_error"),
    session_event("turn_start"),
    event("unload"),
    state("viewport_pos"),
    state("vim_mode"),
    state("vim_pending_input"),
    state("work_busy"),
    session_state("work_continuation_token"),
    state("work_elapsed_ms"),
    state("work_foreground_count"),
    state("work_foreground_elapsed_ms"),
    state("work_label"),
    state("work_outcome"),
    session_state("work_pause_kind"),
    state("work_retry_attempt"),
    state("work_retry_remaining_ms"),
    state("work_state"),
];

/// Built-in names of `kind`, sorted. Every scalar setting adds its
/// `settings_<key>` state signal.
fn builtin_names(kind: SignalKind) -> Vec<&'static str> {
    let settings = crate::config::SETTINGS
        .iter()
        .filter(|_| kind == SignalKind::State)
        .map(|decl| decl.signal);
    let mut names: Vec<&'static str> = BUILTIN_SIGNALS
        .iter()
        .filter(|signal| signal.kind == kind)
        .map(|signal| signal.name)
        .chain(settings)
        .collect();
    names.sort_unstable();
    names
}

pub fn builtin_state_names() -> Vec<&'static str> {
    builtin_names(SignalKind::State)
}

pub fn builtin_event_names() -> Vec<&'static str> {
    builtin_names(SignalKind::Event)
}

fn set_tool_args(lua: &mlua::Lua, event: &mlua::Table, args: &ToolArgs) {
    let Ok(table) = lua.create_table() else {
        return;
    };
    for (name, value) in args.iter() {
        if let Ok(value) = crate::lua::value::from_json(lua, value) {
            let _ = table.set(name.as_str(), value);
        }
    }
    let _ = event.set("args", table);
}

/// Register projectors and declare all built-in signals with their initial values.
pub(crate) fn build_with_builtins(seeds: SignalSeeds) -> Signals {
    let mut signals = Signals::new();

    signals.register_lua_projector::<String, _>(|s, lua| match lua.create_string(s.as_str()) {
        Ok(s) => mlua::Value::String(s),
        Err(_) => mlua::Value::Nil,
    });
    signals.register_lua_projector::<Option<String>, _>(|value, lua| match value {
        Some(value) => lua
            .create_string(value.as_str())
            .map_or(mlua::Value::Nil, mlua::Value::String),
        None => mlua::Value::Nil,
    });
    signals.register_lua_projector::<Option<protocol::session::PublicReason>, _>(|reason, lua| {
        use protocol::session::PublicReason;
        let label = match reason {
            Some(PublicReason::Permission) => "permission",
            Some(PublicReason::Question) => "question",
            _ => return mlua::Value::Nil,
        };
        lua.create_string(label)
            .map_or(mlua::Value::Nil, mlua::Value::String)
    });
    signals.register_lua_projector::<bool, _>(|b, _| mlua::Value::Boolean(*b));
    signals.register_lua_projector::<crate::config::SettingValue, _>(|value, lua| {
        use crate::config::SettingValue;
        match value {
            SettingValue::Bool(b) => mlua::Value::Boolean(*b),
            SettingValue::Number(n) => mlua::Value::Number(*n),
            SettingValue::String(s) => lua
                .create_string(s.as_str())
                .map_or(mlua::Value::Nil, mlua::Value::String),
        }
    });
    signals.register_lua_projector::<u32, _>(|n, _| mlua::Value::Integer(*n as i64));
    signals.register_lua_projector::<u64, _>(|n, _| mlua::Value::Integer(*n as i64));
    signals.register_lua_projector::<u8, _>(|n, _| mlua::Value::Integer(*n as i64));
    signals.register_lua_projector::<f64, _>(|n, _| mlua::Value::Number(*n));
    signals.register_lua_projector::<Option<AttachmentPosition>, _>(|position, lua| {
        let Some(pos) = position else {
            return mlua::Value::Nil;
        };
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("key", pos.key as i64);
        let _ = t.set("row", pos.row);
        let _ = t.set("col", pos.col);
        let _ = t.set("width", pos.screen.0);
        let _ = t.set("height", pos.screen.1);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<CursorPos, _>(|p, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("line", p.line as i64);
        let _ = t.set("col", p.col as i64);
        let _ = t.set("scroll_pct", p.scroll_pct as i64);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<ViewportPos, _>(|p, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("scroll_pct", p.scroll_pct as i64);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<EventStub, _>(|_, _| mlua::Value::Nil);
    // `None` fields are absent so plugins can write `usage.prompt_tokens or 0`.
    signals.register_lua_projector::<TokenUsage, _>(|u, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        if let Some(n) = u.context_tokens {
            let _ = t.set("context_tokens", n);
        }
        if let Some(n) = u.prompt_tokens {
            let _ = t.set("prompt_tokens", n);
        }
        if let Some(n) = u.completion_tokens {
            let _ = t.set("completion_tokens", n);
        }
        if let Some(n) = u.cache_read_tokens {
            let _ = t.set("cache_read_tokens", n);
        }
        if let Some(n) = u.cache_write_tokens {
            let _ = t.set("cache_write_tokens", n);
        }
        if let Some(n) = u.reasoning_tokens {
            let _ = t.set("reasoning_tokens", n);
        }
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<TurnMeta, _>(|m, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("elapsed_ms", m.elapsed_ms);
        if let Some(tps) = m.avg_tps {
            let _ = t.set("avg_tps", tps);
        }
        if let Some(tps) = m.display_tps {
            let _ = t.set("display_tps", tps);
        }
        let _ = t.set("interrupted", m.interrupted);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<GenerationEvent, _>(|e, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("kind", e.kind);
        if let Some(reason) = e.reason {
            let _ = t.set("reason", reason);
        }
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<TurnError, _>(|e, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("message", e.message.as_str());
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<ConfirmResolved, _>(|r, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("handle_id", r.handle_id);
        let _ = t.set("decision", r.decision.as_str());
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<HistoryDelta, _>(|d, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("kind", d.kind.as_str());
        let _ = t.set("count", d.count as i64);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<TurnEnd, _>(|e, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("cancelled", e.cancelled);
        if let Some(token) = e.continuation_token {
            let _ = t.set("continuation_token", token);
        }
        if let Some(kind) = &e.error_kind {
            let _ = t.set("error_kind", kind.as_str());
        }
        if let Some(retry_at_ms) = e.retry_at_ms {
            let _ = t.set("retry_at_ms", retry_at_ms);
        }
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<ToolStart, _>(|s, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("tool", s.tool.as_str());
        set_tool_args(lua, &t, &s.args);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<PromptSubmit, _>(|s, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("kind", s.kind);
        let _ = t.set("empty", s.empty);
        let _ = t.set("modal", s.modal);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<NoticeInvalidation, _>(|event, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        event.project(&t);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<NoticeEvent, _>(|event, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("kind", event.notice.kind.as_str());
        let _ = t.set("source", event.notice.source.as_str());
        let _ = t.set("body", event.notice.body.as_str());
        let _ = t.set("sticky", event.sticky);
        event.scope.project(&t);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<SplitResized, _>(|s, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("key", s.key.as_str());
        if let Ok(size) = crate::lua::value::from_json(lua, &s.size) {
            let _ = t.set("size", size);
        }
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<CwdChanged, _>(|s, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("cwd", s.cwd.as_str());
        let _ = t.set("root", s.root.as_str());
        let _ = t.set("previous_root", s.previous_root.as_str());
        let _ = t.set("cause", s.cause);
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<ToolEnd, _>(|s, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("tool", s.tool.as_str());
        let _ = t.set("is_error", s.is_error);
        set_tool_args(lua, &t, &s.args);
        if let Some(n) = s.elapsed_ms {
            let _ = t.set("elapsed_ms", n);
        }
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<StreamDelta, _>(|d, lua| {
        let Ok(t) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        let _ = t.set("kind", d.kind.as_str());
        let _ = t.set("bytes", d.bytes);
        let _ = t.set("text", d.text.as_str());
        if let Some(cid) = &d.call_id {
            let _ = t.set("call_id", cid.as_str());
        }
        if let Some(name) = &d.tool_name {
            let _ = t.set("tool_name", name.as_str());
        }
        mlua::Value::Table(t)
    });
    signals.register_lua_projector::<ConfirmRequested, _>(|request, lua| {
        request
            .to_lua(lua)
            .map_or(mlua::Value::Nil, mlua::Value::Table)
    });

    signals.declare("vim_mode", seeds.vim_mode);
    signals.declare("mode", seeds.mode);
    signals.declare("mode_pending", false);
    signals.declare("auto_continue_status", None::<String>);
    signals.declare("model", seeds.model);
    signals.declare("reasoning", seeds.reasoning);
    signals.declare("reasoning_pending", false);
    signals.declare("fast_mode", false);
    signals.declare("tokens_used", TokenUsage::default());
    signals.declare("cwd", seeds.cwd);
    signals.declare("cwd_branch", String::new());
    signals.declare("cwd_managed_worktree", false);
    signals.declare("cwd_project", String::new());
    signals.declare("cwd_root", String::new());
    signals.declare("cwd_worktree", String::new());
    signals.declare("cwd_worktree_path", String::new());
    signals.declare("session_epoch", 0u64);
    signals.declare("session_slug", String::new());
    signals.declare("session_title", seeds.session_title);
    for decl in crate::config::SETTINGS {
        signals.declare(decl.signal, (decl.read)(&seeds.settings));
    }
    signals.declare("branch", seeds.branch);
    signals.declare("history_epoch", 0u64);
    signals.declare("input_epoch", 0u64);
    signals.declare("tps", 0.0f64);
    signals.declare("task_label", String::new());
    signals.declare("running_procs", 0u32);
    signals.declare("running_agents", 0u32);
    signals.declare(
        "pending_interaction",
        None::<protocol::session::PublicReason>,
    );
    signals.declare("docked_dialog", false);
    // Terminals report focus changes only, not the state at launch.
    signals.declare("terminal_focused", true);
    signals.declare("prompt_attachment", None::<AttachmentPosition>);
    signals.declare("prompt_queue_revision", 0u64);
    signals.declare("prompt_resize_active", false);
    signals.declare("prompt_stashed", false);
    signals.declare("cursor_pos", CursorPos::default());
    signals.declare("viewport_pos", ViewportPos::default());

    signals.register_lua_projector::<Vec<WorkBusyEntry>, _>(|v, lua| {
        let Ok(out) = lua.create_table() else {
            return mlua::Value::Nil;
        };
        for (i, e) in v.iter().enumerate() {
            let Ok(t) = lua.create_table() else { continue };
            let _ = t.set("id", e.id);
            let _ = t.set("label", e.label.as_str());
            let _ = out.set(i + 1, t);
        }
        mlua::Value::Table(out)
    });
    signals.declare("work_state", String::from("idle"));
    signals.declare("agent_status", String::from("idle"));
    signals.declare("work_label", String::new());
    signals.declare("work_elapsed_ms", 0u64);
    signals.declare("work_foreground_count", 0u32);
    signals.declare("work_foreground_elapsed_ms", 0u64);
    signals.declare("work_busy", Vec::<WorkBusyEntry>::new());
    signals.declare("work_continuation_token", 0u64);
    signals.declare("work_pause_kind", String::new());
    signals.declare("work_outcome", String::new());
    signals.declare("work_retry_attempt", 0u32);
    signals.declare("work_retry_remaining_ms", 0u64);

    signals.declare("keymap_pending", String::new());
    signals.declare("vim_pending_input", String::new());
    signals.declare("confirm_requested", ConfirmRequested::default());

    for signal in BUILTIN_SIGNALS
        .iter()
        .filter(|signal| signal.kind == SignalKind::Event)
    {
        signals.declare_event(signal.name);
    }

    signals
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::Lua;

    fn handle(lua: &Lua, src: &str) -> Rc<LuaHandle> {
        let func: mlua::Function = lua.load(src).eval().expect("load");
        Rc::new(LuaHandle::from_func(lua, func).expect("registry"))
    }

    #[test]
    fn builtin_signal_metadata_matches_declarations() {
        let signals = build_with_builtins(SignalSeeds {
            vim_mode: "insert".into(),
            mode: "read".into(),
            model: Some("model".into()),
            reasoning: "off".into(),
            cwd: "/tmp".into(),
            session_title: "session".into(),
            branch: "main".into(),
            settings: Default::default(),
        });
        let mut declared: Vec<_> = signals.names().collect();
        let mut metadata = builtin_state_names();
        metadata.extend(builtin_event_names());
        declared.sort_unstable();
        metadata.sort_unstable();
        assert_eq!(declared, metadata);
        for signal in BUILTIN_SIGNALS {
            assert_eq!(
                signals.kind(signal.name),
                Some(signal.kind),
                "builtin signal `{}` is declared with the wrong kind",
                signal.name
            );
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "set_dyn on event `tick`")]
    fn set_dyn_on_event_is_a_caller_bug() {
        let mut c = Signals::new();
        c.declare_event("tick");
        c.set_dyn("tick", Rc::new(1u32));
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "emit_dyn on state signal `count`")]
    fn emit_dyn_on_state_is_a_caller_bug() {
        let mut c = Signals::new();
        c.declare("count", 0u32);
        c.emit_dyn("count", Rc::new(1u32));
    }

    #[test]
    fn get_state_lua_reports_the_kind_of_events() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.declare_event("tick");
        assert_eq!(
            c.get_state_lua("tick", &lua, 0).unwrap_err(),
            SignalKind::Event
        );
        assert!(matches!(
            c.get_state_lua("missing", &lua, 0),
            Ok(mlua::Value::Nil)
        ));
    }

    #[test]
    fn set_without_subscribers_does_not_queue() {
        let mut c = Signals::new();
        c.declare("count", 0u32);
        c.set_dyn("count", Rc::new(1u32));
        assert!(!c.has_pending());
        assert_eq!(c.drain_pending().len(), 0);
    }

    #[test]
    fn subscribe_queues_fire_on_set() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.declare("count", 0u32);
        let id = c
            .subscribe_kind(
                "count",
                SubscriberKind::Lua(handle(&lua, "function(v) end")),
            )
            .expect("declared");
        assert!(id == 0); // first subscription is id 0
        c.set_dyn("count", Rc::new(5u32));
        assert!(c.has_pending());
        let fires = c.drain_pending();
        assert_eq!(fires.len(), 1);
        assert_eq!(fires[0].name, "count");
        assert_eq!(fires[0].callbacks.len(), 1);
        // Snapshot carries the post-set value.
        assert_eq!(fires[0].value.downcast_ref::<u32>(), Some(&5u32));
    }

    #[test]
    fn has_subscribers_counts_listeners() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.declare("tps", 0.0f64);
        assert!(!c.has_subscribers("tps"));
        let id = c
            .subscribe_kind("tps", SubscriberKind::Lua(handle(&lua, "function() end")))
            .unwrap();
        assert!(c.has_subscribers("tps"));
        c.unsubscribe("tps", id);
        assert!(!c.has_subscribers("tps"));
    }

    #[test]
    fn unsubscribe_removes_callback() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.declare("count", 0u32);
        let id = c
            .subscribe_kind("count", SubscriberKind::Lua(handle(&lua, "function() end")))
            .unwrap();
        assert!(c.unsubscribe("count", id));
        c.set_dyn("count", Rc::new(1u32));
        // No subscribers, no pending fire.
        assert!(!c.has_pending());
        // Unsubscribing again is a no-op.
        assert!(!c.unsubscribe("count", id));
    }

    #[test]
    fn snapshot_carries_value_at_set_time() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.declare("count", 0u32);
        c.subscribe_kind("count", SubscriberKind::Lua(handle(&lua, "function() end")))
            .unwrap();
        c.set_dyn("count", Rc::new(1u32));
        c.set_dyn("count", Rc::new(2u32));
        let fires = c.drain_pending();
        assert_eq!(fires.len(), 2);
        assert_eq!(fires[0].value.downcast_ref::<u32>(), Some(&1u32));
        assert_eq!(fires[1].value.downcast_ref::<u32>(), Some(&2u32));
    }

    #[test]
    fn fire_carries_prev_value() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.declare("count", 7u32);
        c.subscribe_kind("count", SubscriberKind::Lua(handle(&lua, "function() end")))
            .unwrap();
        // First publish: prev = initial value from declare.
        c.set_dyn("count", Rc::new(8u32));
        // Second publish: prev = the value set by the first publish.
        c.set_dyn("count", Rc::new(9u32));
        let fires = c.drain_pending();
        assert_eq!(fires.len(), 2);
        assert_eq!(fires[0].value.downcast_ref::<u32>(), Some(&8u32));
        assert_eq!(
            fires[0]
                .prev
                .as_deref()
                .and_then(|v| v.downcast_ref::<u32>()),
            Some(&7u32)
        );
        assert_eq!(fires[1].value.downcast_ref::<u32>(), Some(&9u32));
        assert_eq!(
            fires[1]
                .prev
                .as_deref()
                .and_then(|v| v.downcast_ref::<u32>()),
            Some(&8u32)
        );
    }

    #[test]
    fn redeclare_resets_value_and_drops_subscribers() {
        let lua = Lua::new();
        let mut c = Signals::new();
        c.register_lua_projector::<bool, _>(|b, _| mlua::Value::Boolean(*b));
        c.declare("flag", false);
        c.subscribe_kind("flag", SubscriberKind::Lua(handle(&lua, "function() end")))
            .unwrap();
        c.declare("flag", true);
        match c.get_lua("flag", &lua) {
            mlua::Value::Boolean(true) => {}
            other => panic!("expected Boolean(true), got {other:?}"),
        }
        c.set_dyn("flag", Rc::new(false));
        // Redeclare dropped the prior subscriber.
        assert!(!c.has_pending());
    }

    #[test]
    fn subscribe_returns_none_for_undeclared() {
        let lua = Lua::new();
        let mut c = Signals::new();
        assert!(c
            .subscribe_kind(
                "missing",
                SubscriberKind::Lua(handle(&lua, "function() end"))
            )
            .is_none());
    }

    #[test]
    fn lua_signal_value_round_trip() {
        let lua = Lua::new();
        let value: mlua::Value = lua.load("\"hello\"").eval().unwrap();
        let key = lua.create_registry_value(value).unwrap();
        let mut c = Signals::new();
        c.declare("greeting", LuaSignalValue { key, generation: 0 });
        match c.get_lua("greeting", &lua) {
            mlua::Value::String(s) => {
                assert_eq!(s.to_str().unwrap(), "hello");
            }
            other => panic!("expected String(hello), got {other:?}"),
        }
    }

    #[test]
    fn builtin_seeds_declare_every_signal() {
        let lua = Lua::new();
        let signals = build_with_builtins(SignalSeeds {
            vim_mode: "Insert".into(),
            mode: "read".into(),
            model: Some("anthropic/claude-opus-4-7".into()),
            reasoning: "off".into(),
            cwd: "/tmp/work".into(),
            session_title: String::new(),
            branch: String::new(),
            settings: Default::default(),
        });

        // Stateful signals with primitive projectors return their seeds.
        for (name, expected) in [
            ("vim_mode", "Insert"),
            ("mode", "read"),
            ("model", "anthropic/claude-opus-4-7"),
            ("reasoning", "off"),
            ("cwd", "/tmp/work"),
        ] {
            match signals.get_lua(name, &lua) {
                mlua::Value::String(s) => assert_eq!(s.to_str().unwrap(), expected),
                other => panic!("signal {name}: expected String({expected}), got {other:?}"),
            }
        }

        // Absent state and event payloads project to nil.
        for name in [
            "auto_continue_status",
            "history",
            "turn_complete",
            "turn_error",
            "confirm_resolved",
            "session_started",
            "session_ended",
        ] {
            assert!(
                matches!(signals.get_lua(name, &lua), mlua::Value::Nil),
                "signal {name} should project to Nil"
            );
        }

        // `history_epoch` initialises at 0 and projects as a Lua integer via
        // the u64 projector.
        assert!(matches!(
            signals.get_lua("history_epoch", &lua),
            mlua::Value::Integer(0)
        ));

        // `tokens_used` initialises as `TokenUsage::default()` whose
        // every field is `None`; the projector returns an empty table.
        match signals.get_lua("tokens_used", &lua) {
            mlua::Value::Table(t) => {
                assert_eq!(t.len().unwrap(), 0);
                assert_eq!(t.pairs::<String, i64>().count(), 0);
            }
            other => panic!("expected Table, got {other:?}"),
        }

        // Nullable state must still have a declared slot and a Lua projector.
        for signal in BUILTIN_SIGNALS {
            let name = signal.name;
            let slot = signals
                .slots
                .get(name)
                .unwrap_or_else(|| panic!("builtin signal `{name}` is not declared"));
            assert!(
                signal.kind == SignalKind::Event
                    || signals
                        .lua_projectors
                        .contains_key(&(*slot.value).type_id()),
                "builtin state signal `{name}` has no Lua projector"
            );
        }
    }

    #[test]
    fn token_usage_projector_emits_named_fields() {
        let lua = Lua::new();
        let mut c = Signals::new();
        // The TokenUsage projector lives in build_with_builtins; mirror
        // the registration here so the unit test is hermetic.
        c.register_lua_projector::<TokenUsage, _>(|u, lua| {
            let Ok(t) = lua.create_table() else {
                return mlua::Value::Nil;
            };
            if let Some(n) = u.context_tokens {
                let _ = t.set("context_tokens", n);
            }
            if let Some(n) = u.prompt_tokens {
                let _ = t.set("prompt_tokens", n);
            }
            if let Some(n) = u.completion_tokens {
                let _ = t.set("completion_tokens", n);
            }
            mlua::Value::Table(t)
        });
        c.declare(
            "tokens_used",
            TokenUsage {
                context_tokens: Some(1690),
                prompt_tokens: Some(1234),
                completion_tokens: Some(456),
                ..Default::default()
            },
        );
        match c.get_lua("tokens_used", &lua) {
            mlua::Value::Table(t) => {
                assert_eq!(t.get::<i64>("prompt_tokens").unwrap(), 1234);
                assert_eq!(t.get::<i64>("context_tokens").unwrap(), 1690);
                assert_eq!(t.get::<i64>("completion_tokens").unwrap(), 456);
                // Absent fields surface as nil - not 0 - so plugins can
                // distinguish "no data" from "0 tokens".
                assert!(matches!(
                    t.get::<mlua::Value>("reasoning_tokens").unwrap(),
                    mlua::Value::Nil
                ));
            }
            other => panic!("expected Table, got {other:?}"),
        }
    }

    #[test]
    fn event_payload_projectors_emit_named_fields() {
        let lua = Lua::new();
        let signals = build_with_builtins(SignalSeeds {
            vim_mode: "Insert".into(),
            mode: "read".into(),
            model: Some("m".into()),
            reasoning: "off".into(),
            cwd: "/".into(),
            session_title: String::new(),
            branch: String::new(),
            settings: Default::default(),
        });

        // Emit typed payloads - Signals::project_to_lua keys on the
        // payload's TypeId, so the typed projector takes over.
        let mut signals = signals;
        for name in builtin_event_names() {
            signals
                .subscribe_kind(name, SubscriberKind::Lua(handle(&lua, "function() end")))
                .expect("builtin event should be declared");
        }
        signals.emit_dyn(
            "turn_complete",
            Rc::new(TurnMeta {
                elapsed_ms: 12000,
                avg_tps: Some(33.5),
                display_tps: Some(33.5),
                interrupted: false,
            }),
        );
        signals.emit_dyn(
            "turn_error",
            Rc::new(TurnError {
                message: "boom".into(),
            }),
        );
        signals.emit_dyn(
            "turn_end",
            Rc::new(TurnEnd {
                cancelled: true,
                continuation_token: Some(9),
                error_kind: Some("quota".into()),
                retry_at_ms: Some(123_000),
            }),
        );
        signals.emit_dyn(
            "confirm_resolved",
            Rc::new(ConfirmResolved {
                handle_id: 7,
                decision: "session".into(),
            }),
        );
        signals.emit_dyn(
            "history",
            Rc::new(HistoryDelta {
                kind: "set".into(),
                count: 4,
            }),
        );
        signals.emit_dyn("session_started", Rc::new(String::from("sess-001")));
        signals.set_dyn(
            "confirm_requested",
            Rc::new(ConfirmRequested {
                handle_id: 42,
                call: std::sync::Arc::new(protocol::ask::ToolRequest {
                    tool: "bash".into(),
                    summary: protocol::StyledLines::from_plain("ls"),
                    access: protocol::Access::Write,
                    ..Default::default()
                }),
            }),
        );

        let fires = signals.drain_pending();
        let projected = |name: &str| {
            let fire = fires
                .iter()
                .find(|fire| fire.name == name)
                .unwrap_or_else(|| panic!("`{name}` did not fire"));
            signals.project_to_lua(&*fire.value, &lua)
        };

        match projected("turn_complete") {
            mlua::Value::Table(t) => {
                assert_eq!(t.get::<i64>("elapsed_ms").unwrap(), 12000);
                assert!((t.get::<f64>("avg_tps").unwrap() - 33.5).abs() < f64::EPSILON);
                assert!((t.get::<f64>("display_tps").unwrap() - 33.5).abs() < f64::EPSILON);
                assert!(!t.get::<bool>("interrupted").unwrap());
            }
            other => panic!("expected Table, got {other:?}"),
        }
        match projected("turn_error") {
            mlua::Value::Table(t) => {
                assert_eq!(t.get::<String>("message").unwrap(), "boom");
            }
            other => panic!("expected Table, got {other:?}"),
        }
        match projected("turn_end") {
            mlua::Value::Table(t) => {
                assert!(t.get::<bool>("cancelled").unwrap());
                assert_eq!(t.get::<i64>("continuation_token").unwrap(), 9);
                assert_eq!(t.get::<String>("error_kind").unwrap(), "quota");
                assert_eq!(t.get::<i64>("retry_at_ms").unwrap(), 123_000);
            }
            other => panic!("expected Table, got {other:?}"),
        }
        match projected("confirm_resolved") {
            mlua::Value::Table(t) => {
                assert_eq!(t.get::<i64>("handle_id").unwrap(), 7);
                assert_eq!(t.get::<String>("decision").unwrap(), "session");
            }
            other => panic!("expected Table, got {other:?}"),
        }
        match projected("history") {
            mlua::Value::Table(t) => {
                assert_eq!(t.get::<String>("kind").unwrap(), "set");
                assert_eq!(t.get::<i64>("count").unwrap(), 4);
            }
            other => panic!("expected Table, got {other:?}"),
        }
        match projected("session_started") {
            mlua::Value::String(s) => assert_eq!(s.to_str().unwrap(), "sess-001"),
            other => panic!("expected String, got {other:?}"),
        }
        match signals.get_lua("confirm_requested", &lua) {
            mlua::Value::Table(t) => {
                assert_eq!(t.get::<i64>("handle_id").unwrap(), 42);
                assert_eq!(t.get::<String>("tool_name").unwrap(), "bash");
                let summary: mlua::Table = t.get("summary").unwrap();
                let line: mlua::Table = summary.get(1).unwrap();
                let span: mlua::Table = line.get(1).unwrap();
                assert_eq!(span.get::<String>("text").unwrap(), "ls");
                assert_eq!(t.get::<String>("access").unwrap(), "write");
            }
            other => panic!("expected Table, got {other:?}"),
        }
    }

    #[test]
    fn builtin_signals_queue_subscribers_on_write() {
        // Every write in the engine pipeline reaches the right setter or
        // emitter and queues subscribers.
        let lua = Lua::new();
        let mut signals = build_with_builtins(SignalSeeds {
            vim_mode: "Insert".into(),
            mode: "read".into(),
            model: Some("m".into()),
            reasoning: "off".into(),
            cwd: "/".into(),
            session_title: String::new(),
            branch: String::new(),
            settings: Default::default(),
        });

        // Subscribe to a mix of state and event built-in signals.
        for name in [
            "mode",
            "turn_complete",
            "turn_error",
            "tool_start",
            "tool_end",
            "history",
            "confirm_requested",
            "confirm_resolved",
        ] {
            signals
                .subscribe_kind(name, SubscriberKind::Lua(handle(&lua, "function() end")))
                .expect("builtin signal should be declared");
        }

        signals.set_dyn("mode", Rc::new("write".to_string()));
        signals.emit_dyn(
            "turn_complete",
            Rc::new(TurnMeta {
                elapsed_ms: 100,
                avg_tps: None,
                display_tps: None,
                interrupted: false,
            }),
        );
        signals.emit_dyn(
            "turn_error",
            Rc::new(TurnError {
                message: "err".into(),
            }),
        );
        signals.emit_dyn(
            "tool_start",
            Rc::new(ToolStart {
                tool: "bash".into(),
                args: ToolArgs::default(),
            }),
        );
        signals.emit_dyn(
            "tool_end",
            Rc::new(ToolEnd {
                tool: "bash".into(),
                args: ToolArgs::default(),
                is_error: false,
                elapsed_ms: None,
            }),
        );
        signals.emit_dyn(
            "history",
            Rc::new(HistoryDelta {
                kind: "append".into(),
                count: 1,
            }),
        );
        signals.set_dyn(
            "confirm_requested",
            Rc::new(ConfirmRequested {
                handle_id: 1,
                call: std::sync::Arc::new(protocol::ask::ToolRequest {
                    tool: "bash".into(),
                    summary: protocol::StyledLines::from_plain("ls"),
                    access: protocol::Access::Full,
                    ..Default::default()
                }),
            }),
        );
        signals.emit_dyn(
            "confirm_resolved",
            Rc::new(ConfirmResolved {
                handle_id: 1,
                decision: "yes".into(),
            }),
        );

        let fires = signals.drain_pending();
        let names: std::collections::HashSet<_> = fires.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            fires.len(),
            8,
            "missing signals: {:?}",
            [
                "mode",
                "turn_complete",
                "turn_error",
                "tool_start",
                "tool_end",
                "history",
                "confirm_requested",
                "confirm_resolved"
            ]
            .iter()
            .filter(|n| !names.contains(**n))
            .collect::<Vec<_>>()
        );
        for expected in [
            "mode",
            "turn_complete",
            "turn_error",
            "tool_start",
            "tool_end",
            "history",
            "confirm_requested",
            "confirm_resolved",
        ] {
            assert!(
                names.contains(expected),
                "expected {expected} to fire subscribers"
            );
        }
    }
}
