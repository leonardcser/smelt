//! What a session saved, read without opening it. Whoever owns the session is
//! neither disturbed nor asked.
use crate::conversation::{Page, Query};
use crate::error::StoreContext;
use crate::turns::{self, Submission, TurnLog};
use crate::{SessionStorage, SessionStoreResult};
use protocol::session::{
    ControlError, EndedHow, Ending, SessionError, SubmissionInfo, SubmissionState, TurnRecord,
};
use protocol::HistoryItem;

pub struct SavedSession {
    reader: smelt_store::SessionReader,
    /// An unfinished turn belongs to whoever owns the session. Without an
    /// owner it ended with its process.
    turns: TurnLog,
    /// What waits for the next process, oldest first.
    queued: Vec<Submission>,
}

impl SessionStorage {
    pub fn saved(&self, id: &str) -> SessionStoreResult<SavedSession> {
        let address = self.resolve(id)?;
        let reader = address.reader().context("open session")?;
        let log = |reader: &smelt_store::SessionReader| {
            crate::storage::turn_log(reader.turns().context("read turn results")?)
        };
        let mut turns = log(&reader)?;
        if turns.is_running() && !self.store().is_owned(&address.session_id) {
            // The owner may have finished and ended since the first read.
            turns = log(&reader)?;
            turns.close_interrupted();
        }
        let queued = turns::queued(reader.queue().context("read queue")?);
        Ok(SavedSession {
            reader,
            turns,
            queued,
        })
    }

    /// Why no process answers for the session.
    pub fn silence(&self, id: &str) -> SessionStoreResult<ControlError> {
        let id = self.resolve(id)?.session_id;
        let session = self.store().session(&id).context("read session")?;
        Ok(match session {
            Some(session) if !self.store().is_owned(&id) => ControlError::NotRunning {
                ended: self.ending(&session),
            },
            _ => ControlError::UnknownSession,
        })
    }

    /// How the session ended, unless it runs. `None` too for what only another
    /// version of smelt understands.
    pub(crate) fn ending(&self, session: &smelt_store::CatalogSession) -> Option<Ending> {
        let said = |session: &smelt_store::CatalogSession| -> Option<Option<Ending>> {
            serde_json::from_str(session.ended.as_deref()?).ok()
        };
        let before = said(session)?;
        // Its owner may be about to say that it runs.
        if self.store().is_owned(&session.id) {
            return None;
        }
        if before.is_some() {
            return before;
        }
        // The owner may have ended in order since the first read.
        let session = self.store().session(&session.id).ok()??;
        Some(said(&session)?.unwrap_or_else(|| Ending {
            at_ms: session.updated_at.max(0) as u64,
            how: EndedHow::Crashed,
        }))
    }
}

impl SavedSession {
    pub fn turns(&self) -> &TurnLog {
        &self.turns
    }

    pub fn messages(&self, query: Query) -> Result<Page, String> {
        query.saved(&self.reader)
    }

    pub fn turn(&self, id: u64) -> Result<TurnRecord, SessionError> {
        self.turns.find(id)?.record(|index| self.answer(index))
    }

    pub fn submission(&self, id: &str) -> Result<SubmissionState, SessionError> {
        if self.queued.iter().any(|waiting| waiting.id.as_str() == id) {
            return Ok(SubmissionState::Queued);
        }
        self.turns.submitted(id)?.state(|index| self.answer(index))
    }

    /// Newest first.
    pub fn submissions(&self) -> Vec<SubmissionInfo> {
        let queued = self.queued.iter().rev();
        let queued = queued.map(|waiting| waiting.info("queued", None));
        queued.chain(self.turns.submissions()).collect()
    }

    fn answer(&self, index: usize) -> Result<Option<String>, String> {
        let index = index as u64;
        let item = self
            .reader
            .history_range(index, index + 1)
            .map_err(|error| error.to_string())?
            .pop();
        Ok(item.as_ref().and_then(HistoryItem::assistant_text))
    }
}
