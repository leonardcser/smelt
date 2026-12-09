//! The spec `smelt.session.checkpoint` takes, shared by every host.

use mlua::{ObjectLike, Table};

/// A model-context checkpoint to install.
pub struct CheckpointSpec {
    pub kind: String,
    pub summary: String,
    /// 0-based; Lua passes it 1-based.
    pub first_live_message_index: usize,
    pub tokens_before: Option<u32>,
}

impl CheckpointSpec {
    /// Parse `{ kind?, summary, first_live_message_index, tokens_before?,
    /// guard? }`. Returns `None` when `guard` is dead.
    pub fn parse(spec: &Table) -> mlua::Result<Option<Self>> {
        let first_live_message_index = spec
            .get::<usize>("first_live_message_index")?
            .checked_sub(1)
            .ok_or_else(|| {
                mlua::Error::RuntimeError(
                    "smelt.session.checkpoint: first_live_message_index is 1-based".into(),
                )
            })?;
        if let Some(guard) = spec.get::<Option<Table>>("guard")? {
            if !guard.call_method::<bool>("alive", ())? {
                return Ok(None);
            }
        }
        Ok(Some(Self {
            kind: spec
                .get::<Option<String>>("kind")?
                .unwrap_or_else(|| "compaction".into()),
            summary: spec.get("summary")?,
            first_live_message_index,
            tokens_before: spec.get("tokens_before")?,
        }))
    }
}
