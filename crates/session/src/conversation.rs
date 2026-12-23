//! Bounded, newest-first paging. Rows within a page are chronological.
//! The caller authorizes the source and the view on every read.
use crate::{history::HistoryRead, RecordLog, SessionDocument};
pub use protocol::session::{Page, Role, Row, ToolCallRow, View};
use protocol::{HistoryChain, HistoryItem};

fn row(role: Role, text: String) -> Row {
    Row {
        role,
        text,
        reasoning: None,
        tool_calls: Vec::new(),
        tool_call_id: None,
        is_error: false,
    }
}

/// The rows `view` shows for `item`, in order.
fn rows(view: View, item: &HistoryItem) -> Vec<Row> {
    let shown = match item {
        HistoryItem::User {
            display, content, ..
        } => vec![row(
            Role::User,
            match (view, display) {
                (View::Display, Some(text)) => text.clone(),
                _ => content.text_content().into_owned(),
            },
        )],
        HistoryItem::Assistant(step) => {
            let text = step
                .content
                .as_ref()
                .map(|content| content.text_content().into_owned());
            if view != View::Full {
                text.map(|text| row(Role::Assistant, text))
                    .into_iter()
                    .collect()
            } else {
                let calls = step.invocations.iter().map(|call| {
                    let call = call.as_tool_call();
                    ToolCallRow {
                        id: call.id,
                        name: call.function.name,
                        arguments: call.function.arguments,
                    }
                });
                let answer = Row {
                    reasoning: step.reasoning.clone(),
                    tool_calls: calls.collect(),
                    ..row(Role::Assistant, text.unwrap_or_default())
                };
                let results = step.invocations.iter().map(|call| Row {
                    tool_call_id: Some(call.call_id.clone()),
                    is_error: call.result.is_error,
                    ..row(Role::Tool, call.result.content.clone())
                });
                std::iter::once(answer).chain(results).collect()
            }
        }
        _ => Vec::new(),
    };
    shown
        .into_iter()
        .filter(|row| view != View::Display || !row.text.is_empty())
        .collect()
}

pub struct Query {
    pub view: View,
    /// A step's tool results stay with it, so a full page can hold more rows.
    pub limit: usize,
    pub max_bytes: usize,
    pub before: Option<String>,
}

/// Names the items before `end`. The oldest item an earlier page read proves
/// that the history still leads there, whoever has the session open.
#[derive(Clone, Debug, PartialEq)]
struct Cursor {
    end: usize,
    anchor: Option<Anchor>,
}

#[derive(Clone, Debug, PartialEq)]
struct Anchor {
    index: usize,
    digest: String,
}

impl Anchor {
    fn new(index: usize, item: &HistoryItem) -> Self {
        // A chain covers only conversation, and a page can end at a note.
        let identity = match item {
            HistoryItem::Note(note) => HistoryChain::of([&HistoryItem::user(
                protocol::Content::text(note.to_model_text()),
            )]),
            _ => HistoryChain::of([item]),
        };
        let digest = identity.as_bytes()[..12]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self { index, digest }
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.end)?;
        match &self.anchor {
            Some(anchor) => write!(f, ".{}.{}", anchor.index, anchor.digest),
            None => Ok(()),
        }
    }
}

impl Cursor {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.');
        let end = parts.next()?.parse().ok()?;
        let anchor = match (parts.next(), parts.next(), parts.next()) {
            (None, ..) => None,
            (Some(index), Some(digest), None) => Some(Anchor {
                index: index.parse().ok()?,
                digest: digest.to_owned(),
            }),
            _ => return None,
        };
        Some(Self { end, anchor })
    }

    /// `item` is what the history holds now at the anchor.
    fn check(&self, item: Option<&HistoryItem>) -> Result<(), String> {
        let holds = self.anchor.as_ref().is_none_or(|anchor| {
            item.is_some_and(|item| Anchor::new(anchor.index, item) == *anchor)
        });
        holds.then_some(()).ok_or_else(|| CHANGED.into())
    }
}

const CHANGED: &str = "conversation changed or invalid cursor; restart paging";
const SCAN_LIMIT: usize = 1024;

/// The most rows and text one page may hold.
const PAGE_ROWS: usize = 200;
const PAGE_BYTES: usize = 2 * 1024 * 1024;

impl Query {
    /// A page as any reader may ask for it.
    pub fn page(view: View, limit: usize, before: Option<String>) -> Result<Self, String> {
        if !(1..=PAGE_ROWS).contains(&limit) {
            return Err(format!("limit must be between 1 and {PAGE_ROWS}"));
        }
        Ok(Self {
            view,
            limit,
            max_bytes: PAGE_BYTES,
            before,
        })
    }

    /// Reaches back for the latest answer, see [`Page::last_answer`].
    pub fn last() -> Self {
        Self {
            view: View::Display,
            limit: usize::MAX,
            max_bytes: PAGE_BYTES,
            before: None,
        }
    }

    fn cursor(&self, len: usize) -> Result<Cursor, String> {
        if self.limit == 0 || self.max_bytes == 0 {
            return Err("empty conversation read budget".into());
        }
        let Some(before) = &self.before else {
            return Ok(Cursor {
                end: len,
                anchor: None,
            });
        };
        Cursor::parse(before)
            .filter(|cursor| cursor.end <= len)
            .ok_or_else(|| CHANGED.into())
    }

    /// Read a session this process has open.
    pub fn live<R: RecordLog>(self, doc: &SessionDocument<R>) -> Result<Read, String> {
        let cursor = self.cursor(doc.history_len())?;
        let history = doc
            .history()
            .tail_before(cursor.end, SCAN_LIMIT, Some(self.max_bytes))?;
        let anchor = cursor
            .anchor
            .as_ref()
            .map(|anchor| doc.history().range_read(anchor.index..anchor.index + 1));
        let storage =
            history.needs_storage() || anchor.as_ref().is_some_and(|anchor| anchor.needs_storage());
        Ok(Read {
            guard: storage.then(|| doc.read_guard()),
            history,
            anchor,
            query: self,
            cursor,
        })
    }

    /// Read what a session saved, whoever has it open.
    pub fn saved(self, reader: &smelt_store::SessionReader) -> Result<Page, String> {
        reader
            .read_snapshot(|reader| {
                let cursor = match self.cursor(reader.head()?.history_len.as_usize()) {
                    Ok(cursor) => cursor,
                    Err(error) => return Ok(Err(error)),
                };
                let anchor = match &cursor.anchor {
                    Some(anchor) => {
                        let index = anchor.index as u64;
                        reader.history_range(index, index + 1)?.pop()
                    }
                    None => None,
                };
                let items = reader.history_tail(cursor.end, SCAN_LIMIT, Some(self.max_bytes))?;
                Ok(cursor
                    .check(anchor.as_ref())
                    .map(|()| self.rows(items, cursor)))
            })
            .map_err(|e| e.to_string())?
    }

    fn rows(&self, items: Vec<HistoryItem>, cursor: Cursor) -> Page {
        let skipped = items.is_empty() && cursor.end > 0;
        let mut newest_first = Vec::new();
        let mut scanned = 0;
        for item in items.iter().rev() {
            if newest_first.len() >= self.limit {
                break;
            }
            scanned += 1;
            newest_first.extend(rows(self.view, item).into_iter().rev());
        }
        smelt_perf::perf::record_value("session:conversation_rows_scanned", scanned as u64);
        smelt_perf::perf::record_value(
            "session:conversation_rows_returned",
            newest_first.len() as u64,
        );
        newest_first.reverse();
        let end = cursor.end - scanned - usize::from(skipped);
        // An item too large to return cannot be the anchor: keep the last one.
        let anchor = match scanned {
            0 => cursor.anchor,
            _ => Some(Anchor::new(end, &items[items.len() - scanned])),
        };
        Page {
            rows: newest_first,
            before: (end > 0).then(|| Cursor { end, anchor }.to_string()),
            skipped,
        }
    }
}

/// Capture on the owner, then finish the storage portion off the UI thread.
pub struct Read {
    guard: Option<std::sync::Weak<()>>,
    history: HistoryRead,
    anchor: Option<HistoryRead>,
    query: Query,
    cursor: Cursor,
}

impl Read {
    /// Whether [`Self::finish`] waits for storage. It is quick otherwise.
    pub fn needs_storage(&self) -> bool {
        self.guard.is_some()
    }

    pub fn finish(self) -> Result<Page, String> {
        let anchor = self.anchor.map(HistoryRead::read).transpose()?;
        let items = self.history.read()?;
        if self.guard.is_some_and(|guard| guard.strong_count() == 0) {
            return Err("conversation changed during read; restart paging".into());
        }
        let anchor = anchor.as_ref().and_then(|items| items.first());
        self.cursor.check(anchor)?;
        Ok(self.query.rows(items, self.cursor))
    }
}
