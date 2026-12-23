use super::TuiApp;

#[derive(Clone, Copy)]
pub(crate) enum TranscriptDetailKind {
    LoadedText,
    LoadedBlocks,
}

/// A detail request answered on the next frame, outside the Lua call that made
/// it. The callback gets nil when another session replaced the transcript.
struct PendingTranscriptDetail {
    load_context_id: u64,
    lua_generation: u64,
    kind: TranscriptDetailKind,
    callback: mlua::Function,
}

#[derive(Default)]
pub(super) struct TranscriptDetailRuntime {
    pending: Vec<PendingTranscriptDetail>,
}

impl TuiApp {
    pub(crate) fn request_transcript_detail(
        &mut self,
        kind: TranscriptDetailKind,
        callback: mlua::Function,
    ) {
        let load_context_id = self.conversation.transcript().load_context_id();
        self.transcript_detail
            .pending
            .push(PendingTranscriptDetail {
                load_context_id,
                lua_generation: self.lua.id,
                kind,
                callback,
            });
        self.request_urgent_render();
    }

    pub(super) fn complete_pending_transcript_details(&mut self) {
        let pending = std::mem::take(&mut self.transcript_detail.pending);
        for detail in pending {
            if detail.lua_generation != self.lua.id {
                continue;
            }
            if detail.load_context_id != self.conversation.transcript().load_context_id() {
                if let Err(error) =
                    crate::lua::scope_app(self, move || detail.callback.call::<()>(()))
                {
                    self.lua
                        .execution()
                        .record_error(format!("transcript detail callback: {error}"));
                }
                continue;
            }

            let callback_result = match detail.kind {
                TranscriptDetailKind::LoadedText => {
                    let text = self.materialize_loaded_transcript_display_rows().join("\n");
                    crate::lua::scope_app(self, move || detail.callback.call::<()>(text))
                        .map_err(|error| format!("loaded transcript text callback: {error}"))
                }
                TranscriptDetailKind::LoadedBlocks => {
                    let snapshots = self.loaded_transcript_block_snapshots();
                    let table = (|| -> mlua::Result<mlua::Table> {
                        let table = self
                            .lua
                            .lua()
                            .create_table_with_capacity(snapshots.len(), 0)?;
                        for (index, snapshot) in snapshots.into_iter().enumerate() {
                            table.set(
                                index + 1,
                                crate::lua::api::transcript::block_snapshot_table(
                                    self.lua.lua(),
                                    snapshot,
                                )?,
                            )?;
                        }
                        Ok(table)
                    })();
                    table
                        .and_then(|table| {
                            crate::lua::scope_app(self, move || detail.callback.call::<()>(table))
                        })
                        .map_err(|error| format!("loaded transcript blocks callback: {error}"))
                }
            };

            if let Err(error) = callback_result {
                self.lua.execution().record_error(error);
            }
        }
    }
}
