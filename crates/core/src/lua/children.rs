//! Child processes started through `smelt.process.spawn`. They belong to the
//! generation that started them: retiring it drops them, which kills them.

use crate::child_process::{ChildEvent, ChildProcess};
use crate::lua::event_stream::{EventStream, StreamEvent};

pub struct ChildEntry {
    pub process: ChildProcess,
    pub events: EventStream<ChildEvent>,
}

/// In Lua, `{ kind = "stdout"|"stderr", data }` with raw bytes, then a last
/// `{ kind = "exit", code?, signal? }`.
impl StreamEvent for ChildEvent {
    fn merge(&mut self, next: Self) -> Option<Self> {
        match (self, next) {
            (ChildEvent::Stdout(data), ChildEvent::Stdout(more))
            | (ChildEvent::Stderr(data), ChildEvent::Stderr(more))
                if data.len() + more.len() <= 64 * 1024 =>
            {
                data.extend_from_slice(&more);
                None
            }
            (_, next) => Some(next),
        }
    }

    fn into_lua(self, lua: &mlua::Lua) -> mlua::Result<mlua::Value> {
        let event = lua.create_table()?;
        match self {
            ChildEvent::Stdout(data) => {
                event.set("kind", "stdout")?;
                event.set("data", lua.create_string(data)?)?;
            }
            ChildEvent::Stderr(data) => {
                event.set("kind", "stderr")?;
                event.set("data", lua.create_string(data)?)?;
            }
            ChildEvent::Exit(exit) => {
                event.set("kind", "exit")?;
                event.set("code", exit.code)?;
                event.set("signal", exit.signal)?;
            }
        }
        Ok(mlua::Value::Table(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child_process::ChildExit;

    #[test]
    fn output_of_one_stream_merges_and_the_exit_stays_apart() {
        let mut out = ChildEvent::Stdout(b"a".to_vec());
        assert_eq!(out.merge(ChildEvent::Stdout(b"\xff".to_vec())), None);
        assert_eq!(out, ChildEvent::Stdout(b"a\xff".to_vec()));

        let err = ChildEvent::Stderr(b"e".to_vec());
        assert_eq!(out.merge(err.clone()), Some(err));
        let exit = ChildEvent::Exit(ChildExit::default());
        assert_eq!(out.merge(exit.clone()), Some(exit));
    }
}
