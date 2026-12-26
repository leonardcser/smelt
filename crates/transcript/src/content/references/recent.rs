//! A bounded snapshot of completed source blocks, independent of display rows.
use super::{extract, Format, Reference};
use crate::transcript_model::{Block, BlockHistory, BlockId, BlockOrigin, Status, ToolState};
use std::collections::{HashMap, HashSet};

const RECORDS: usize = 32;
const PART_BYTES: usize = 12_000;
const PART_MATCHES: usize = 128;
/// Tool arguments that name a file or a page.
const REFERENCE_ARGUMENTS: [&str; 4] = ["file_path", "path", "notebook_path", "url"];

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

/// A block as it was when its references were read.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Version {
    block: BlockId,
    content_hash: u64,
    tool_revision: u64,
}

#[derive(Default)]
pub struct Cache {
    session: String,
    sources: Option<Vec<Source>>,
    blocks: HashMap<Version, Vec<Part>>,
}

/// The latest finished records.
pub struct Window {
    query: Query,
    records: Vec<(Version, Vec<Part>)>,
    cache: Cache,
}

impl Window {
    pub fn capture(history: &BlockHistory, session: &str, query: Query, mut cache: Cache) -> Self {
        if cache.session != session || cache.sources != query.sources {
            cache.blocks.clear();
            cache.session = session.to_owned();
            cache.sources = query.sources.clone();
        }
        let records = history
            .blocks()
            .iter()
            .rev()
            .copied()
            .filter(|id| history.is_persisted(*id))
            .take(RECORDS)
            .filter(|id| history.status(*id) == Some(Status::Done))
            .filter_map(|id| {
                let version = Version {
                    block: id,
                    content_hash: history.content_hash(id),
                    tool_revision: history.sidecar_hash(id),
                };
                let parts = cache.blocks.remove(&version);
                let block = history.block(id)?;
                let read = || query.parts(block, history.tool_state(id), history.block_origin(id));
                Some((version, parts.unwrap_or_else(read)))
            })
            .collect();
        Self {
            query,
            records,
            cache,
        }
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
            Block::ToolCall { summary, args, .. } => {
                if wants(ToolSummary) && !summary.is_empty() {
                    push(ToolSummary, Format::Plain, tail(&summary.as_plain_text()));
                }
                if wants(ToolArgument) {
                    for key in REFERENCE_ARGUMENTS {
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
        for (version, mut parts) in self.records {
            if results.len() >= limit {
                break;
            }
            for part in &mut parts {
                // One assistant message can span multiple Markdown blocks.
                let group = match part.origin {
                    Some(BlockOrigin::History(i)) if part.source == Source::Assistant => {
                        (true, i as u64)
                    }
                    _ => (false, version.block.get()),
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
        let mut history = BlockHistory::default();
        let text = |s: &str| Block::Text { content: s.into() };
        let id = history.push(text("old.rs"));
        history.push(text("keep.rs"));
        let (_, cache) =
            Window::capture(&history, "s", Query::default(), Cache::default()).lookup();
        history.rewrite(id, text("changed.rs"));
        history.push(text("new.rs"));
        let window = Window::capture(&history, "s", Query::default(), cache);
        assert!(matches!(window.records[1].1[0].content, Content::Parsed(_)));
        let (hits, _) = window.lookup();
        assert_eq!(
            hits.iter()
                .map(|h| h.reference.text.as_str())
                .collect::<Vec<_>>(),
            ["new.rs", "keep.rs", "changed.rs"]
        );
    }
}
