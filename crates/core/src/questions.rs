//! What Lua of the session asks its user, until someone answers.

use serde_json::Value;
use std::collections::BTreeMap;

pub struct Question {
    /// What kind of question it is, which decides how a UI shows it.
    pub name: String,
    pub data: Value,
    /// The Lua wait that takes the answer.
    pub task: u64,
}

#[derive(Default)]
pub struct Questions {
    pending: BTreeMap<u64, Question>,
    last: u64,
}

impl Questions {
    pub fn open(&mut self, question: Question) -> u64 {
        self.last += 1;
        self.pending.insert(self.last, question);
        self.last
    }

    /// Oldest first.
    pub fn pending(&self) -> impl Iterator<Item = (u64, &Question)> {
        self.pending.iter().map(|(id, question)| (*id, question))
    }

    /// Ends question `id`. Only the first answer gets it.
    pub fn take(&mut self, id: u64) -> Option<Question> {
        self.pending.remove(&id)
    }

    /// The Lua that waited for the answers is gone.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}
