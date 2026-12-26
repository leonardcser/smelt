//! What a session does on its own, whoever looks at it.

use super::*;
use protocol::{Content, HistoryItem};
use smelt_harness::session::agent::*;
use smelt_harness::session::queue::Literal;
use smelt_harness::session::turn::TurnEnd;
use smelt_harness::session::{CommandScope, Event};
use smelt_transcript::transcript_model::Block;

mod agent;
mod archive;
mod choices;
mod conversation;
mod cwd;
mod history;
mod host_dispatch;
mod lua_api;
mod rewind;
mod shell_escape;
