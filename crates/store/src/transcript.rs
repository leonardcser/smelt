use crate::document;
use crate::error::{Result, StoreError};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredTranscriptBlock {
    pub block_idx: u64,
    pub history_idx: Option<u64>,
    pub kind: String,
    /// The start of the block's text, as navigation lists show it.
    pub first_line: String,
    pub content_hash: String,
    pub block_json: String,
    pub origin_json: Option<String>,
    pub tool_state_json: Option<String>,
    pub tool_render_revision: u64,
}

impl StoredTranscriptBlock {
    /// About how much memory the record takes once read.
    pub fn bytes(&self) -> usize {
        self.block_json.len() + self.tool_state_json.as_ref().map_or(0, String::len)
    }
}

/// The `payload` column: a document of block, origin and tool state as one line
/// of compact JSON each, an empty line for a missing value.
pub(crate) fn encode_payload(
    conn: &rusqlite::Connection,
    row: document::RowKey,
    block_json: &str,
    origin_json: Option<&str>,
    tool_state_json: Option<&str>,
) -> Result<Vec<u8>> {
    let lines = [Some(block_json), origin_json, tool_state_json];
    if lines.iter().flatten().any(|line| line.contains('\n')) {
        return Err(StoreError::Integrity(
            "transcript payload JSON must be compact".to_owned(),
        ));
    }
    let text = lines.map(Option::unwrap_or_default).join("\n");
    document::store(conn, row, text.as_bytes())
}

/// Block, origin and tool state JSON from a `payload` column.
pub(crate) fn decode_payload(
    conn: &rusqlite::Connection,
    cell: &[u8],
) -> Result<(String, Option<String>, Option<String>)> {
    let text = String::from_utf8(document::load(conn, cell)?.into_owned())
        .map_err(|_| StoreError::Integrity("transcript payload is not UTF-8".to_owned()))?;
    let mut lines = text.split('\n').map(str::to_owned);
    let (Some(block), Some(origin), Some(tool_state), None) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return Err(StoreError::Integrity(
            "transcript payload must have three lines".to_owned(),
        ));
    };
    let optional = |line: String| (!line.is_empty()).then_some(line);
    Ok((block, optional(origin), optional(tool_state)))
}
