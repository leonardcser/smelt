//! Signals of a session whose UI is in another process.
//!
//! The session sends the values of its state signals and its events as plain
//! data. The UI keeps a copy, which Lua there reads like its own signals.

use super::{SignalKind, Signals};
use crate::lua::value;
use protocol::feed::Event;
use serde_json::Value;
use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

/// How many events wait for someone who follows the session.
const WAITING_EVENTS: usize = 64;

/// What these signals are to the session.
pub(super) enum Side {
    /// It writes them. `events` were not sent yet.
    Session {
        events: VecDeque<(String, Rc<dyn Any>)>,
    },
    /// They show a session elsewhere, whose signals had these values last.
    Copy { states: BTreeMap<String, Value> },
}

impl Default for Side {
    fn default() -> Self {
        Self::Session {
            events: VecDeque::new(),
        }
    }
}

impl Side {
    pub(super) fn shows_copy(&self) -> bool {
        matches!(self, Self::Copy { .. })
    }

    pub(super) fn occurred(&mut self, name: &str, payload: &Rc<dyn Any>) {
        if let Self::Session { events } = self {
            if events.len() == WAITING_EVENTS {
                events.pop_front();
            }
            events.push_back((name.to_owned(), Rc::clone(payload)));
        }
    }
}

impl Signals {
    /// The state signals of the session, by name. One whose value is not plain
    /// data is left out.
    pub fn session_states(&self, lua: &mlua::Lua) -> BTreeMap<String, Value> {
        self.slots
            .iter()
            .filter(|(_, slot)| slot.of_session && slot.kind == SignalKind::State)
            .filter_map(|(name, slot)| {
                let shown = self.project_to_lua(&*slot.value, lua);
                Some((name.clone(), value::to_json(lua, &shown).ok()?))
            })
            .collect()
    }

    /// The events of the session since the last call.
    pub fn take_session_events(&mut self, lua: &mlua::Lua) -> Vec<Event> {
        let Side::Session { events } = &mut self.side else {
            return Vec::new();
        };
        let events = std::mem::take(events);
        events
            .into_iter()
            .filter_map(|(name, payload)| {
                let payload = self.project_to_lua(&*payload, lua);
                let payload = value::to_json(lua, &payload).ok()?;
                Some(Event { name, payload })
            })
            .collect()
    }

    /// Show the signals of a session elsewhere from now on.
    pub fn show_session_elsewhere(&mut self) {
        self.side = Side::Copy {
            states: BTreeMap::new(),
        };
    }

    /// Take over the values that the shown session sent.
    pub fn show_session_states(&mut self, sent: BTreeMap<String, Value>) {
        for (name, value) in &sent {
            self.show_session_state(name, value);
        }
        if let Side::Copy { states } = &mut self.side {
            states.extend(sent);
        }
    }

    fn show_session_state(&mut self, name: &str, value: &Value) {
        let Some(slot) = self.slots.get(name) else {
            return;
        };
        if slot.of_session && slot.value.downcast_ref::<Value>() != Some(value) {
            self.write_state(name, Rc::new(value.clone()));
        }
    }

    /// Declare that the session writes the Lua signal `name`.
    pub(crate) fn belongs_to_session(&mut self, name: &str) {
        if let Some(slot) = self.slots.get_mut(name) {
            slot.of_session = true;
        }
        let known = match &self.side {
            Side::Copy { states } => states.get(name).cloned(),
            Side::Session { .. } => None,
        };
        if let Some(value) = known {
            self.show_session_state(name, &value);
        }
    }

    /// Whether the session elsewhere writes signal `name`.
    pub(crate) fn is_copy(&self, name: &str) -> bool {
        self.side.shows_copy() && self.slots.get(name).is_some_and(|slot| slot.of_session)
    }

    /// Tell the subscribers here about an event of the shown session.
    pub fn relay_event(&mut self, name: &str, payload: Value) {
        let known = self.slots.get(name);
        if known.is_some_and(|slot| slot.of_session && slot.kind == SignalKind::Event) {
            self.emit_dyn(name, Rc::new(payload));
        }
    }
}
