//! Counts how often a fuzz check that depends on the state it finds compares
//! anything, so that one which stopped doing so shows.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// How often a check was reached, and how often it compared something then.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub compared: u64,
    pub reached: u64,
}

impl std::ops::AddAssign for Count {
    fn add_assign(&mut self, other: Self) {
        self.compared += other.compared;
        self.reached += other.reached;
    }
}

static COUNTS: Mutex<BTreeMap<&'static str, Count>> = Mutex::new(BTreeMap::new());

/// Counts that the check `name` was reached, and returns whether it `applies`.
pub fn applies(name: &'static str, applies: bool) -> bool {
    *COUNTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(name)
        .or_default() += Count {
        compared: u64::from(applies),
        reached: 1,
    };
    applies
}

/// The counts of this process by check.
pub fn counts() -> BTreeMap<&'static str, Count> {
    COUNTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}
