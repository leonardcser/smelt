//! A bounded snapshot of completed source blocks, independent of display rows.
use super::{extract, Format, Reference};
use crate::transcript_model::{
    tool_summary_text, Block, BlockHistory, BlockOrigin, Status, ToolState, TranscriptBlockRecord,
    REFERENCE_ARGUMENTS,
};
use smelt_store::TranscriptVersion;
use std::collections::{HashMap, HashSet};

const RECORDS: usize = 32;
const PART_BYTES: usize = 12_000;
const PART_MATCHES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Assistant,
    User,
    ToolSummary,
    ToolArgument,
    ToolOutput,
    Exec,
    Delivery,
}

#[derive(Default)]
pub struct Query {
    pub sources: Option<Vec<Source>>,
    pub kinds: Option<Vec<super::Kind>>,
    pub limit: Option<usize>,
    pub per_source: Option<usize>,
}

struct Part {
    origin: Option<BlockOrigin>,
    source: Source,
    tool: Option<String>,
    content: Content,
}

enum Content {
    Pending(Format, usize, String),
    Parsed(Vec<Reference>),
}

#[derive(Default)]
pub struct Cache {
    session: String,
    sources: Option<Vec<Source>>,
    blocks: HashMap<TranscriptVersion, Vec<Part>>,
}

// Only unloaded records may fall back to storage, never a live stream.
enum Slot {
    Unloaded,
    Streaming,
    Ready(TranscriptVersion, Vec<Part>),
}

pub struct Window {
    query: Query,
    start: usize,
    slots: Vec<Slot>,
    cache: Cache,
}

impl Window {
    pub fn capture(history: &BlockHistory, session: &str, query: Query, mut cache: Cache) -> Self {
        if cache.session != session || cache.sources != query.sources {
            cache.blocks.clear();
            cache.session = session.to_owned();
            cache.sources = query.sources.clone();
        }
        let end = history.record_count();
        let start = end.saturating_sub(RECORDS);
        let mut slots = Vec::with_capacity(end - start);
        for index in start..end {
            let Some(id) = history.block_at_record(index) else {
                slots.push(Slot::Unloaded);
                continue;
            };
            if history.status(id) != Some(Status::Done) {
                slots.push(Slot::Streaming);
                continue;
            }
            let version = TranscriptVersion {
                block_idx: id.get(),
                content_hash: history.content_hash(id),
                tool_revision: history.sidecar_hash(id),
            };
            let parts = cache.blocks.remove(&version).unwrap_or_else(|| {
                query.parts(
                    history.block(id).expect("resident block"),
                    history.tool_state(id),
                    history.block_origin(id),
                )
            });
            slots.push(Slot::Ready(version, parts));
        }
        Self {
            query,
            start,
            slots,
            cache,
        }
    }

    pub fn needs_storage(&self) -> bool {
        self.slots.iter().any(|s| matches!(s, Slot::Unloaded))
    }

    pub fn fill(&mut self, reader: &smelt_store::SessionReader) -> Result<(), String> {
        let mut budget = 1024 * 1024;
        reader
            .visit_transcript_tail(self.start..self.start + self.slots.len(), |header, read| {
                let slot = &mut self.slots[header.index - self.start];
                if !matches!(slot, Slot::Unloaded) || header.text_bytes > budget {
                    return Ok(());
                }
                budget -= header.text_bytes;
                let parts = match self.cache.blocks.remove(&header.version) {
                    Some(parts) => parts,
                    None => {
                        let record = TranscriptBlockRecord::try_from(read()?)?;
                        self.query
                            .parts(&record.block, record.tool_state.as_ref(), record.origin)
                    }
                };
                *slot = Slot::Ready(header.version, parts);
                Ok(())
            })
            .map_err(|e| e.to_string())
    }
}

impl Query {
    fn parts(
        &self,
        block: &Block,
        state: Option<&ToolState>,
        origin: Option<BlockOrigin>,
    ) -> Vec<Part> {
        use Source::*;
        let mut parts = Vec::new();
        let wants = |source| {
            self.sources
                .as_ref()
                .map_or(source == Assistant, |v| v.contains(&source))
        };
        let mut push = |source, format, (mut offset, mut text): (usize, String)| {
            // A tail cut through a token must not turn its suffix into a new reference.
            if offset > 0 {
                let Some(start) = text.find(char::is_whitespace) else {
                    return;
                };
                text = text.split_off(start);
                offset += start;
            }
            if !text.is_empty() {
                parts.push(Part {
                    origin,
                    source,
                    tool: block.tool_name().map(str::to_owned),
                    content: Content::Pending(format, offset, text),
                });
            }
        };
        let tail = |s: &str| {
            let text = smelt_buffer::text::slice(s, s.len().saturating_sub(PART_BYTES)..s.len());
            (s.len() - text.len(), text.to_owned())
        };
        match block {
            Block::Text { content } if wants(Assistant) => {
                push(Assistant, Format::Markdown, content.source_tail(PART_BYTES))
            }
            Block::User { text, .. } if wants(User) => push(User, Format::Plain, tail(text)),
            Block::ToolCall { args, .. } => {
                if let Some(summary) = wants(ToolSummary)
                    .then(|| tool_summary_text(block))
                    .flatten()
                {
                    push(ToolSummary, Format::Plain, tail(&summary));
                }
                if wants(ToolArgument) {
                    for &key in REFERENCE_ARGUMENTS {
                        let Some(field) = args.string_field(key) else {
                            continue;
                        };
                        if field.complete && field.content.len() <= PART_BYTES {
                            let format = if key == "url" {
                                Format::Plain
                            } else {
                                Format::Path
                            };
                            push(ToolArgument, format, field.content.source_tail(PART_BYTES));
                        }
                    }
                }
                if wants(ToolOutput) {
                    if let Some(output) = state.and_then(|s| s.output.as_ref()) {
                        push(
                            ToolOutput,
                            Format::Plain,
                            output.content.source_tail(PART_BYTES),
                        );
                    }
                }
            }
            Block::Exec { output, .. } if wants(Exec) => {
                push(Exec, Format::Plain, output.source_tail(PART_BYTES))
            }
            Block::Delivery { text, body, .. } if wants(Delivery) => {
                push(Delivery, Format::Plain, tail(text));
                if let Some(body) = body {
                    push(Delivery, Format::Plain, body.source_tail(PART_BYTES));
                }
            }
            _ => {}
        }
        parts
    }
}

pub struct Hit {
    pub source: Source,
    pub tool: Option<String>,
    pub reference: Reference,
}

impl Window {
    pub fn lookup(self) -> (Vec<Hit>, Cache) {
        let mut results = Vec::new();
        let mut groups = HashMap::<_, HashSet<_>>::new();
        let mut cache = self.cache;
        cache.blocks.clear();
        let limit = self.query.limit.unwrap_or(256).min(1024);
        for slot in self.slots.into_iter().rev() {
            let Slot::Ready(version, mut parts) = slot else {
                continue;
            };
            if results.len() >= limit {
                break;
            }
            for part in &mut parts {
                // One assistant message can span multiple Markdown blocks.
                let group = match part.origin {
                    Some(BlockOrigin::History(i)) if part.source == Source::Assistant => {
                        (true, i as u64)
                    }
                    _ => (false, version.block_idx),
                };
                let seen = groups.entry(part.source).or_default();
                seen.insert(group);
                if seen.len() > self.query.per_source.unwrap_or(RECORDS) {
                    continue;
                }
                if let Content::Pending(format, offset, text) = &part.content {
                    let mut refs = extract(text, *format, PART_MATCHES);
                    for r in &mut refs {
                        r.range.start += offset;
                        r.range.end += offset;
                    }
                    part.content = Content::Parsed(refs);
                }
                if let Content::Parsed(refs) = &part.content {
                    results.extend(
                        refs.iter()
                            .filter(|r| {
                                self.query
                                    .kinds
                                    .as_ref()
                                    .is_none_or(|k| k.contains(&r.target.kind()))
                            })
                            .take(limit - results.len())
                            .map(|r| Hit {
                                source: part.source,
                                tool: part.tool.clone(),
                                reference: r.clone(),
                            }),
                    );
                }
            }
            // Don't retain raw text for skipped fields, or cache a partial projection.
            if parts
                .iter()
                .all(|p| matches!(p.content, Content::Parsed(_)))
            {
                cache.blocks.insert(version, parts);
            }
        }
        (results, cache)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_references_follow_rewrites_and_keep_unchanged_blocks() {
        let mut history = BlockHistory::new();
        let text = |s: &str| Block::Text { content: s.into() };
        let id = history.push(text("old.rs"));
        history.push(text("keep.rs"));
        let (_, cache) =
            Window::capture(&history, "s", Query::default(), Cache::default()).lookup();
        history.rewrite(id, text("changed.rs"));
        history.push(text("new.rs"));
        let window = Window::capture(&history, "s", Query::default(), cache);
        assert!(
            matches!(&window.slots[1], Slot::Ready(_, parts) if matches!(parts[0].content, Content::Parsed(_)))
        );
        let (hits, _) = window.lookup();
        assert_eq!(
            hits.iter()
                .map(|h| h.reference.text.as_str())
                .collect::<Vec<_>>(),
            ["new.rs", "keep.rs", "changed.rs"]
        );
    }
}
