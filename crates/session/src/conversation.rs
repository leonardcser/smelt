//! Bounded, newest-first paging. Rows within a page are chronological.
//! The caller authorizes the source and the view on every read.
use crate::{history::HistoryRead, RecordLog, SessionDocument};
pub use protocol::session::{Page, Role, Row};
use protocol::HistoryItem;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// User-facing input instead of expanded model input, where available.
    Display,
    /// User and assistant content, without notes, reasoning or tool traffic.
    Content,
}

impl View {
    fn row(self, item: &HistoryItem) -> Option<Row> {
        let (role, text) = match item {
            HistoryItem::User {
                display, content, ..
            } => (
                Role::User,
                match (self, display) {
                    (Self::Display, Some(text)) => text.clone(),
                    _ => content.text_content().into_owned(),
                },
            ),
            HistoryItem::Assistant(step) => (
                Role::Assistant,
                step.content.as_ref()?.text_content().into_owned(),
            ),
            _ => return None,
        };
        (self == Self::Content || !text.is_empty()).then_some(Row { role, text })
    }

    /// Project already captured history, including an unbounded local Lua read.
    pub fn rows(self, history: &[HistoryItem], limit: usize) -> Vec<Row> {
        self.project(history, limit).0
    }

    fn project(self, history: &[HistoryItem], limit: usize) -> (Vec<Row>, usize) {
        let mut scanned = 0;
        let mut rows: Vec<_> = history
            .iter()
            .rev()
            .inspect(|_| scanned += 1)
            .filter_map(|item| self.row(item))
            .take(limit)
            .collect();
        rows.reverse();
        smelt_perf::perf::record_value("session:conversation_rows_scanned", scanned as u64);
        smelt_perf::perf::record_value("session:conversation_rows_returned", rows.len() as u64);
        (rows, scanned)
    }
}

pub struct Query {
    pub view: View,
    pub limit: usize,
    pub max_bytes: usize,
    pub before: Option<String>,
}

/// Capture on the owner, then finish the storage portion off the UI thread.
pub struct Read {
    guard: Option<std::sync::Weak<()>>,
    history: HistoryRead,
    query: Query,
    boundary: String,
    end: usize,
}

const SCAN_LIMIT: usize = 1024;

impl Query {
    fn end(&self, boundary: &str, len: usize) -> Result<usize, String> {
        if self.limit == 0 || self.max_bytes == 0 {
            return Err("empty conversation read budget".into());
        }
        let Some(cursor) = &self.before else {
            return Ok(len);
        };
        cursor
            .strip_prefix(boundary)
            .and_then(|s| s.parse().ok())
            .filter(|end| *end <= len)
            .ok_or_else(|| "conversation changed or invalid cursor; restart paging".into())
    }

    /// `owner` identifies this opening of the session, not its durable ID.
    pub fn live<R: RecordLog>(self, doc: &SessionDocument<R>, owner: &str) -> Result<Read, String> {
        let boundary = format!(
            "{owner}:{:?}:live:{}:{}:",
            self.view,
            doc.revision(),
            doc.history_len()
        );
        let end = self.end(&boundary, doc.history_len())?;
        let history = doc
            .history()
            .tail_before(end, SCAN_LIMIT, Some(self.max_bytes))?;
        Ok(Read {
            guard: history.needs_storage().then(|| doc.read_guard()),
            history,
            query: self,
            boundary,
            end,
        })
    }

    /// A committed snapshot. No owner, writer or live runtime is required.
    pub fn saved(self, reader: &smelt_store::SessionReader) -> Result<Page, String> {
        reader
            .read_snapshot(|reader| {
                let len = reader.head()?.history_len.as_usize();
                let chain = reader.history_chain_before(len as u64)?;
                let key = protocol::HistoryIdentity {
                    len,
                    chain,
                    checkpoint: None,
                }
                .key();
                let boundary = format!("{}:{:?}:saved:{key}:", reader.session_id(), self.view);
                let end = match self.end(&boundary, len) {
                    Ok(end) => end,
                    Err(error) => return Ok(Err(error)),
                };
                let items = reader.history_tail(end, SCAN_LIMIT, Some(self.max_bytes))?;
                Ok(Ok(self.page(items, boundary, end)))
            })
            .map_err(|e| e.to_string())?
    }

    fn page(&self, items: Vec<HistoryItem>, boundary: String, mut end: usize) -> Page {
        let skipped = items.is_empty() && end > 0;
        let (rows, scanned) = self.view.project(&items, self.limit);
        end -= scanned + usize::from(skipped);
        Page {
            rows,
            before: (end > 0).then(|| format!("{boundary}{end}")),
            skipped,
        }
    }
}

impl Read {
    pub fn finish(self) -> Result<Page, String> {
        let items = self.history.read()?;
        if self.guard.is_some_and(|guard| guard.strong_count() == 0) {
            return Err("conversation changed during read; restart paging".into());
        }
        Ok(self.query.page(items, self.boundary, self.end))
    }
}
