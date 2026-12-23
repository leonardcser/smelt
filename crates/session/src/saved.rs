//! What a session saved, read without opening it. Whoever owns the session is
//! neither disturbed nor asked.
use crate::conversation::{Page, Query};
use crate::error::StoreContext;
use crate::turns::TurnLog;
use crate::{SessionStorage, SessionStoreResult};
use protocol::session::{SessionError, SubmissionState, TurnRecord};
use protocol::HistoryItem;

pub struct SavedSession {
    reader: smelt_store::SessionReader,
    /// An unfinished turn belongs to whoever owns the session. Without an
    /// owner it ended with its process.
    turns: TurnLog,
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
        Ok(SavedSession { reader, turns })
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
        self.turns.submitted(id)?.state(|index| self.answer(index))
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
