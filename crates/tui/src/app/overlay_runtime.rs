use super::search::{SearchBackend, SearchSession, SearchState};
use super::transcript::TranscriptSearchMatch;
use super::{DeferredDialog, DeferredDialogs};
use crate::commands::{ExecEvent, ExecHandle, ShellSink};
use crate::smelt_edit::{DocRange, TextRange};

/// Owns transient overlay state and process execution associated with overlays.
///
/// Overlay windows and buffers remain canonical resources in `Ui`. This owner
/// returns their IDs to the coordinator when UI resources must be opened or
/// closed instead of reaching into `Ui` itself.
#[derive(Default)]
pub(crate) struct OverlayRuntime {
    execution: Option<ExecHandle>,
    shell_id: u64,
    search: SearchState,
    deferred_dialogs: DeferredDialogs,
    /// Each approval is actionable only from the modal that opened for it.
    pub(crate) approvals: std::collections::HashMap<crate::smelt_edit::ModalOwner, u64>,
}

impl OverlayRuntime {
    pub(crate) fn install_execution(&mut self, handle: ExecHandle) {
        self.execution = Some(handle);
    }

    pub(crate) fn execution_is_running(&self) -> bool {
        self.execution.is_some()
    }

    pub(crate) fn execution_sink(&self) -> Option<ShellSink> {
        self.execution.as_ref().map(|handle| handle.sink)
    }

    pub(crate) fn next_shell_id(&mut self) -> u64 {
        self.shell_id += 1;
        self.shell_id
    }

    pub(crate) fn shell_id(&self) -> u64 {
        self.shell_id
    }

    pub(crate) fn cancel_execution(&mut self) -> bool {
        // Keep receiving through the terminal event, including the final
        // bounded output and the supervisor's actual termination reason.
        let Some(handle) = self.execution.as_ref() else {
            return false;
        };
        if handle.kill.is_cancelled() {
            return false;
        }
        handle.kill.cancel();
        true
    }

    pub(crate) fn cancel_shell(&mut self, id: u64) -> bool {
        self.shell_id == id
            && self.execution_sink() == Some(ShellSink::Command)
            && self.cancel_execution()
    }

    pub(crate) async fn next_execution_event(&mut self) -> Option<ExecEvent> {
        let Some(handle) = self.execution.as_mut() else {
            return std::future::pending().await;
        };
        let mut event = handle.rx.recv().await?;
        // Cross into Lua once per burst, not per line. The final document
        // supersedes any preview still queued when the process ends.
        if let (ShellSink::Command, ExecEvent::Output(batch)) = (handle.sink, &mut event) {
            while batch.len() < 64 * 1024 {
                match handle.rx.try_recv() {
                    Ok(ExecEvent::Output(line)) => {
                        batch.push('\n');
                        batch.push_str(&line);
                    }
                    Ok(done) => return Some(done),
                    Err(_) => break,
                }
            }
        }
        Some(event)
    }

    pub(crate) fn finish_execution(&mut self) {
        self.execution = None;
    }

    pub(super) fn search_state(&self) -> &SearchState {
        &self.search
    }

    pub(super) fn search_state_mut(&mut self) -> &mut SearchState {
        &mut self.search
    }

    pub(crate) fn search_session(&self) -> Option<&SearchSession> {
        self.search.session.as_ref()
    }

    pub(crate) fn take_search_session(&mut self) -> Option<SearchSession> {
        self.search.session.take()
    }

    pub(crate) fn install_search_session(&mut self, session: SearchSession) {
        self.search.session = Some(session);
    }

    pub(crate) fn replace_full_search_match(&mut self, range: DocRange) {
        let Some(SearchSession {
            backend: SearchBackend::Full {
                matches, current, ..
            },
            ..
        }) = self.search.session.as_mut()
        else {
            return;
        };
        matches.clear();
        matches.push(TextRange::Rows(range));
        *current = Some(0);
    }

    pub(crate) fn refresh_full_search(
        &mut self,
        matches: Vec<TextRange>,
        current: Option<usize>,
        changedtick: u64,
    ) {
        let Some(SearchSession {
            backend:
                SearchBackend::Full {
                    matches: session_matches,
                    current: session_current,
                    changedtick: session_changedtick,
                },
            ..
        }) = self.search.session.as_mut()
        else {
            return;
        };
        *session_matches = matches;
        *session_current = current;
        *session_changedtick = changedtick;
    }

    pub(crate) fn replace_current_transcript_search_match(
        &mut self,
        matched: TranscriptSearchMatch,
    ) {
        let Some(SearchSession {
            backend: SearchBackend::Transcript(transcript),
            ..
        }) = self.search.session.as_mut()
        else {
            return;
        };
        let Some(current) = transcript.current else {
            return;
        };
        let Some(active) = transcript.matches.get_mut(current) else {
            return;
        };
        *active = matched;
    }

    pub(super) fn transcript_search_index(
        &self,
    ) -> Option<&super::transcript_search::TranscriptSearchIndex> {
        self.search.transcript_index.as_ref()
    }

    pub(super) fn install_transcript_search_index(
        &mut self,
        index: super::transcript_search::TranscriptSearchIndex,
    ) {
        self.search.transcript_index = Some(index);
    }

    pub(super) fn transcript_search_store(
        &self,
    ) -> Option<&super::transcript_search::TranscriptSearchStore> {
        self.search.transcript_store.as_ref()
    }

    pub(super) fn install_transcript_search_store(
        &mut self,
        store: super::transcript_search::TranscriptSearchStore,
    ) {
        self.search.transcript_store = Some(store);
    }

    /// The next dialog the agent has waiting, if any.
    pub(crate) fn deferred_dialog(&self) -> Option<&DeferredDialog> {
        self.deferred_dialogs.front()
    }

    pub(crate) fn deferred_dialogs_mut(&mut self) -> &mut DeferredDialogs {
        &mut self.deferred_dialogs
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn deferred_dialog_count(&self) -> usize {
        self.deferred_dialogs.len()
    }
}
