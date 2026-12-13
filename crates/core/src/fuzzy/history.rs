//! Prompt-history search behind `smelt.history.search`.
//!
//! Literal matches require every query word. Exact entries and complete
//! prefixes lead, followed by word starts (including partial prefixes),
//! substrings, then fuzzy matches on the first line. Within a tier,
//! matches visible in the picker row beat matches further along the first
//! line, which beat matches on later lines. Prefer phrases and whole words
//! before breaking ties by recency. Uppercase queries are case-sensitive.

use std::collections::{BinaryHeap, HashMap};

use smelt_buffer::text;

use super::{respects_case, CaseMatching, Matcher};

/// Leading characters of the first line that a picker row shows.
const VISIBLE_CHARS: usize = 80;

/// Deduplicated, case-folded history entries, newest first. Built once per
/// history revision so a keystroke only scans.
pub struct HistoryIndex {
    entries: Vec<IndexedEntry>,
}

struct IndexedEntry {
    /// Position in the oldest-first history.
    index: usize,
    frequency: usize,
    /// Keep the original prompt for recall. Match against trimmed text.
    text: Box<str>,
    /// Only store a second copy when case folding changes the text.
    folded: Option<Box<str>>,
    trimmed: std::ops::Range<usize>,
}

impl IndexedEntry {
    fn trimmed(&self) -> &str {
        text::slice(&self.text, self.trimmed.clone())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HistoryMatch<'a> {
    pub text: &'a str,
    /// Latest zero-based position in the oldest-first history.
    pub index: usize,
    pub frequency: usize,
    pub tier: Tier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Recent,
    Exact,
    Prefix,
    WordStart,
    Substring,
    Fuzzy,
}

/// Where the furthest matched text of an entry ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Placement {
    /// Within the leading characters a picker row shows.
    Visible,
    /// Further along the first line.
    Label,
    /// On a later line.
    Body,
}

/// A whole phrase beats an unfinished prefix, then other partial phrases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Shape {
    Whole,
    PartialPrefix,
    Partial,
    Separate { partial: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Quality {
    Exact,
    Prefix,
    WordStart(Placement, Shape),
    Substring(Placement, Shape),
    Fuzzy(std::cmp::Reverse<u16>),
}

impl Quality {
    fn tier(self) -> Tier {
        match self {
            Self::Exact => Tier::Exact,
            Self::Prefix | Self::WordStart(_, Shape::PartialPrefix) => Tier::Prefix,
            Self::WordStart(..) => Tier::WordStart,
            Self::Substring(..) => Tier::Substring,
            Self::Fuzzy(_) => Tier::Fuzzy,
        }
    }
}

/// Sort key of one match; lower is better.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    quality: Quality,
    /// Position in the newest-first index.
    recency: usize,
}

impl HistoryIndex {
    /// Index `entries`, given oldest first.
    pub fn build<'a>(
        entries: impl DoubleEndedIterator<Item = &'a str> + ExactSizeIterator,
    ) -> Self {
        let total = entries.len();
        let mut seen = HashMap::with_capacity(total);
        let mut indexed = Vec::with_capacity(total);
        for (index, entry) in entries.enumerate().rev() {
            let tail = text::trim_start_whitespace(entry);
            let start = entry.len() - tail.len();
            let trimmed = text::trim_end_whitespace(tail);
            if trimmed.is_empty() {
                continue;
            }
            let slot = seen.entry(trimmed).or_insert_with(|| {
                let folded = trimmed.to_lowercase();
                indexed.push(IndexedEntry {
                    index,
                    frequency: 0,
                    text: entry.into(),
                    trimmed: start..start + trimmed.len(),
                    folded: (trimmed != folded).then(|| folded.into_boxed_str()),
                });
                indexed.len() - 1
            });
            indexed[*slot].frequency += 1;
        }
        Self { entries: indexed }
    }

    /// Up to `limit` history positions (oldest-first indices) matching
    /// `query`, best first. An empty query lists the newest entries.
    pub fn search(&self, query: &str, limit: usize) -> Vec<usize> {
        self.matches(query, limit).map(|hit| hit.index).collect()
    }

    /// Borrow original prompts without copying their text into the result set.
    pub fn matches(&self, query: &str, limit: usize) -> impl Iterator<Item = HistoryMatch<'_>> {
        let _perf = smelt_perf::perf::begin("fuzzy:history_search");
        let query = text::trim_whitespace(query);
        let ranks = if query.is_empty() || limit == 0 {
            Vec::new()
        } else {
            self.rank(query, limit)
        };
        let recent = if query.is_empty() {
            limit.min(self.entries.len())
        } else {
            0
        };
        (0..recent)
            .map(|i| (i, Tier::Recent))
            .chain(ranks.into_iter().map(|r| (r.recency, r.quality.tier())))
            .map(|(i, tier)| {
                let entry = &self.entries[i];
                HistoryMatch {
                    text: &entry.text,
                    index: entry.index,
                    frequency: entry.frequency,
                    tier,
                }
            })
    }

    fn rank(&self, query: &str, limit: usize) -> Vec<Rank> {
        let case_sensitive = respects_case(CaseMatching::Smart, query);
        let folded_query;
        let needle = if case_sensitive {
            query
        } else {
            folded_query = query.to_lowercase();
            folded_query.as_str()
        };
        let words: Vec<&str> = needle.split_whitespace().collect();

        let mut ranked = BinaryHeap::new();
        for (recency, entry) in self.entries.iter().enumerate() {
            let haystack = if case_sensitive {
                entry.trimmed()
            } else {
                entry.folded.as_deref().unwrap_or_else(|| entry.trimmed())
            };
            if let Some(quality) = literal_rank(haystack, needle, &words) {
                retain_best(&mut ranked, limit, Rank { quality, recency });
            }
        }

        // Only revisit the history if literals did not fill the page. Track
        // the small set of hits, not every miss in the history.
        if ranked.len() < limit && ranked.len() < self.entries.len() {
            let literals: std::collections::HashSet<_> = ranked.iter().map(|r| r.recency).collect();
            let mut matcher = Matcher::new(query, CaseMatching::Smart);
            for (recency, entry) in self.entries.iter().enumerate() {
                if literals.contains(&recency) {
                    continue;
                }
                if let Some(score) = matcher.score(first_line(entry.trimmed())) {
                    let quality = Quality::Fuzzy(std::cmp::Reverse(score));
                    retain_best(&mut ranked, limit, Rank { quality, recency });
                }
            }
        }
        ranked.into_sorted_vec()
    }
}

fn retain_best(heap: &mut BinaryHeap<Rank>, limit: usize, rank: Rank) {
    if heap.len() < limit {
        heap.push(rank);
    } else if let Some(mut worst) = heap.peek_mut() {
        if rank < *worst {
            *worst = rank;
        }
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// Byte offsets where the visible part and the whole of the first line end.
struct Label {
    visible_end: usize,
    end: usize,
}

impl Label {
    fn of(haystack: &str) -> Self {
        let end = haystack.find('\n').unwrap_or(haystack.len());
        let visible_end = text::slice(haystack, 0..end)
            .char_indices()
            .nth(VISIBLE_CHARS)
            .map_or(end, |(pos, _)| pos);
        Self { visible_end, end }
    }

    fn placement(&self, match_end: usize) -> Placement {
        if match_end <= self.visible_end {
            Placement::Visible
        } else if match_end <= self.end {
            Placement::Label
        } else {
            Placement::Body
        }
    }
}

/// Literal tier of `haystack` against the whole `needle` and its `words`,
/// plus where the furthest matched word ends.
fn literal_rank(haystack: &str, needle: &str, words: &[&str]) -> Option<Quality> {
    if haystack == needle {
        return Some(Quality::Exact);
    }
    if let Some(rest) = haystack.strip_prefix(needle) {
        if !rest.starts_with(char::is_alphanumeric) {
            return Some(Quality::Prefix);
        }
        let placement = Label::of(haystack).placement(needle.len());
        return Some(Quality::WordStart(placement, Shape::PartialPrefix));
    }
    let label = Label::of(haystack);
    let mut tier = Tier::WordStart;
    let mut placement = Placement::Visible;
    let mut shape = Shape::Whole;
    for word in words {
        let (word_tier, word_placement, word_shape) = word_rank(haystack, word, &label)?;
        tier = tier.max(word_tier);
        placement = placement.max(word_placement);
        shape = shape.max(word_shape);
    }
    // A buried phrase should not boost unrelated hits on the first line.
    if words.len() > 1 {
        shape = match word_rank(haystack, needle, &label) {
            Some((t, p, phrase)) if t == tier && p == placement => phrase,
            _ => Shape::Separate {
                partial: shape == Shape::Partial,
            },
        };
    }
    Some(if tier == Tier::WordStart {
        Quality::WordStart(placement, shape)
    } else {
        Quality::Substring(placement, shape)
    })
}

/// Best occurrence of `word` in `haystack`: word starts beat mid-word hits,
/// then earlier placements beat later ones.
fn word_rank(haystack: &str, word: &str, label: &Label) -> Option<(Tier, Placement, Shape)> {
    let mut best = None;
    for (pos, _) in haystack.match_indices(word) {
        let tier = if is_word_start(haystack, pos, word) {
            Tier::WordStart
        } else {
            Tier::Substring
        };
        let end = pos + word.len();
        let shape = if text::slice(haystack, end..haystack.len()).starts_with(char::is_alphanumeric)
        {
            Shape::Partial
        } else {
            Shape::Whole
        };
        let candidate = (tier, label.placement(end), shape);
        if best.is_none_or(|best| candidate < best) {
            best = Some(candidate);
        }
        if candidate == (Tier::WordStart, Placement::Visible, Shape::Whole) {
            break;
        }
    }
    best
}

fn is_word_start(haystack: &str, pos: usize, word: &str) -> bool {
    !word.starts_with(char::is_alphanumeric)
        || text::slice(haystack, 0..pos)
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::HistoryIndex;

    /// Search `entries` (oldest first, like the live history) and return the
    /// matching entries best first.
    fn search<'a>(entries: &[&'a str], query: &str) -> Vec<&'a str> {
        HistoryIndex::build(entries.iter().copied())
            .search(query, usize::MAX)
            .into_iter()
            .map(|index| entries[index])
            .collect()
    }

    #[test]
    fn empty_query_lists_newest_first_without_duplicates() {
        assert_eq!(search(&["a", "b", "a", "  "], ""), ["a", "b"]);
    }

    #[test]
    fn exact_entry_beats_prefix_beats_word() {
        let entries = ["please commit", "commit amend", "commit"];
        assert_eq!(
            search(&entries, "commit"),
            ["commit", "commit amend", "please commit"]
        );
    }

    #[test]
    fn whole_word_beats_partial_prefix_without_changing_match_kind() {
        let index =
            HistoryIndex::build(["auth settings", "fix auth bug", "author list"].into_iter());
        let hits: Vec<_> = index
            .matches("auth", 3)
            .map(|hit| (hit.text, hit.tier))
            .collect();
        assert_eq!(
            hits,
            [
                ("auth settings", super::Tier::Prefix),
                ("fix auth bug", super::Tier::WordStart),
                ("author list", super::Tier::Prefix),
            ]
        );
    }

    #[test]
    fn word_start_beats_mid_word() {
        assert_eq!(
            search(&["recommit later", "run commit hooks"], "commit"),
            ["run commit hooks", "recommit later"]
        );
    }

    #[test]
    fn word_prefix_counts_as_word_start() {
        assert_eq!(
            search(&["the fuzz/README.md", "rerun fuzzing"], "fuzz"),
            ["the fuzz/README.md", "rerun fuzzing"]
        );
    }

    #[test]
    fn newer_entry_wins_within_a_tier() {
        assert_eq!(
            search(&["older bun prompt", "newer bun prompt"], "bun"),
            ["newer bun prompt", "older bun prompt"]
        );
    }

    #[test]
    fn every_query_word_must_match_in_any_order() {
        assert_eq!(
            search(
                &["open the resume dialog", "dialog for resume", "resume only"],
                "resume dialog"
            ),
            ["open the resume dialog", "dialog for resume"]
        );
    }

    #[test]
    fn matches_visible_in_the_row_beat_later_first_line_matches() {
        let long = format!("{} fuzz", "word ".repeat(20));
        let entries = ["rerun fuzz", long.as_str()];
        assert_eq!(search(&entries, "fuzz"), [entries[0], entries[1]]);
    }

    #[test]
    fn later_lines_match_after_first_line_hits() {
        let entries = ["fix this:\n\nthe resume dialog lags", "resume dialog lags"];
        assert_eq!(
            search(&entries, "dialog"),
            ["resume dialog lags", "fix this:\n\nthe resume dialog lags"]
        );
    }

    #[test]
    fn fuzzy_first_line_matches_rank_last() {
        assert_eq!(
            search(&["comet", "commit it", "explain commit"], "cmit"),
            ["commit it", "explain commit"]
        );
        assert_eq!(
            search(&["xcmit", "commit it"], "cmit"),
            ["xcmit", "commit it"]
        );
    }

    #[test]
    fn fuzzy_ignores_text_past_the_first_line() {
        assert!(search(&["hello\nc o m m i t"], "cmit").is_empty());
    }

    #[test]
    fn smart_case_turns_sensitive_with_uppercase() {
        let entries = ["readme fix", "README fix"];
        assert_eq!(search(&entries, "readme"), ["README fix", "readme fix"]);
        assert_eq!(search(&entries, "README"), ["README fix"]);
    }

    #[test]
    fn limited_search_keeps_best_literals_and_fills_remaining_slots_with_fuzzy_hits() {
        let index =
            HistoryIndex::build(["commit", "cmit", "commit later", "xcmit", "comet"].into_iter());
        let all = index.search("cmit", usize::MAX);
        assert_eq!(all, [1, 3, 2, 0]);
        for limit in 0..=all.len() {
            assert_eq!(index.search("cmit", limit), all[..limit]);
        }
    }

    #[test]
    fn stored_frequency_does_not_promote_repeated_prompts() {
        let index =
            HistoryIndex::build(["run tests", "Run tests", " run tests ", "run build"].into_iter());
        let hits: Vec<_> = index
            .matches("run", 3)
            .map(|m| (m.index, m.frequency, m.text))
            .collect();
        assert_eq!(
            hits,
            [
                (3, 1, "run build"),
                (2, 2, " run tests "),
                (1, 1, "Run tests")
            ]
        );
    }

    #[test]
    fn non_ascii_text_matches_without_panicking() {
        assert_eq!(search(&["café crème", "naïve"], "crème"), ["café crème"]);
        assert_eq!(search(&["ÉTÉ chaud"], "été"), ["ÉTÉ chaud"]);
    }
}
