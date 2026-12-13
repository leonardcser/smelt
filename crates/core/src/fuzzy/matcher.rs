//! Smith-Waterman fuzzy matcher.
//!
//! A haystack matches when the query is a subsequence of it. A cheap scan
//! finds the window from the first occurrence of the query's first unit to
//! the last occurrence of its last unit; only that window is aligned. The
//! alignment uses affine gaps and rewards matches at the start of the
//! haystack, after a delimiter, on a lowercase-to-uppercase step and in the
//! query's own case, so path segments and identifiers rank first.
//!
//! An ASCII query compares haystack bytes. Any other query compares chars.

use super::{respects_case, CaseMatching};

const MATCH_SCORE: u16 = 12;
const GAP_OPEN_PENALTY: u16 = 5;
const GAP_EXTEND_PENALTY: u16 = 1;
/// Matching the first unit of the haystack.
const PREFIX_BONUS: u16 = 12;
/// Matching a non-delimiter right after an ASCII delimiter, as `w` in
/// `hello_world`.
const DELIMITER_BONUS: u16 = 4;
/// Matching an uppercase letter right after a lowercase one, as `B` in
/// `fooBar`.
const CAPITALIZATION_BONUS: u16 = 4;
/// Matching a unit in the case the query typed it.
const MATCHING_CASE_BONUS: u16 = 4;
/// The haystack equals the query byte for byte.
const EXACT_MATCH_BONUS: u16 = 8;

/// Widest window aligned with Smith-Waterman. Wider windows take the greedy
/// leftmost alignment so a match stays linear in the haystack length.
const MAX_ALIGNED_LEN: usize = 1024;

/// Scores haystacks against one query, reusing its buffers across calls.
pub struct Matcher {
    query: Box<str>,
    /// Compare haystack bytes rather than chars.
    ascii: bool,
    needle: Needle,
    window: Window,
    /// Decoded haystack chars when the query is not ASCII.
    chars: Vec<char>,
}

impl Matcher {
    pub fn new(query: &str, casing: CaseMatching) -> Self {
        let ignore_case = !respects_case(casing, query);
        let ascii = query.is_ascii();
        let needle = if ascii {
            Needle::new(query.bytes(), ignore_case)
        } else {
            Needle::new(query.chars(), ignore_case)
        };
        Self {
            query: query.into(),
            ascii,
            needle,
            window: Window::default(),
            chars: Vec::new(),
        }
    }

    /// Score of `haystack`, higher is better, or `None` when the query is
    /// not a subsequence of it. An empty query matches with score 0.
    pub fn score(&mut self, haystack: &str) -> Option<u16> {
        if self.needle.units.is_empty() {
            return Some(0);
        }
        let score = if self.ascii {
            self.score_units(haystack.as_bytes())
        } else {
            let mut chars = std::mem::take(&mut self.chars);
            chars.clear();
            chars.extend(haystack.chars());
            let score = self.score_units(&chars);
            self.chars = chars;
            score
        }?;
        Some(if haystack == &*self.query {
            score.saturating_add(EXACT_MATCH_BONUS)
        } else {
            score
        })
    }

    fn score_units<U: Unit>(&mut self, haystack: &[U]) -> Option<u16> {
        self.window.load(&self.needle, haystack)?;
        Some(if self.window.width() > MAX_ALIGNED_LEN {
            self.window.greedy(&self.needle, haystack)
        } else {
            self.window.align(&self.needle, haystack)
        })
    }
}

/// A unit of comparison: a byte for ASCII queries, a char otherwise.
trait Unit: Copy {
    fn code(self) -> u32;
    fn lowercase(self) -> u32;

    /// Index of the first unit in `haystack` that compares equal to `key`.
    fn find(needle: &Needle, haystack: &[Self], key: u32) -> Option<usize> {
        haystack.iter().position(|&unit| needle.key(unit) == key)
    }

    /// Index of the last unit in `haystack` that compares equal to `key`.
    fn rfind(needle: &Needle, haystack: &[Self], key: u32) -> Option<usize> {
        haystack.iter().rposition(|&unit| needle.key(unit) == key)
    }
}

/// Bytes scan eight at a time.
impl Unit for u8 {
    fn code(self) -> u32 {
        self.into()
    }

    fn lowercase(self) -> u32 {
        self.to_ascii_lowercase().into()
    }

    fn find(needle: &Needle, haystack: &[u8], key: u32) -> Option<usize> {
        let pattern = BytePattern::new(needle, key);
        let Some(last) = haystack.len().checked_sub(8) else {
            return haystack.iter().position(|&b| pattern.matches(b));
        };
        let mut at = 0;
        loop {
            // The last word may overlap bytes already scanned, which hold no
            // match.
            let word_at = at.min(last);
            let bits = pattern.match_bits(word(haystack, word_at));
            if bits != 0 {
                return Some(word_at + bits.trailing_zeros() as usize / 8);
            }
            if word_at == last {
                return None;
            }
            at += 8;
        }
    }

    fn rfind(needle: &Needle, haystack: &[u8], key: u32) -> Option<usize> {
        let pattern = BytePattern::new(needle, key);
        if haystack.len() < 8 {
            return haystack.iter().rposition(|&b| pattern.matches(b));
        }
        let mut end = haystack.len();
        loop {
            // The first word may overlap bytes already scanned, which hold no
            // match.
            let word_at = end.saturating_sub(8);
            let bits = pattern.match_bits(word(haystack, word_at));
            if bits != 0 {
                return Some(word_at + 7 - bits.leading_zeros() as usize / 8);
            }
            if word_at == 0 {
                return None;
            }
            end = word_at;
        }
    }
}

/// The eight bytes of `haystack` from `at`, first byte lowest.
fn word(haystack: &[u8], at: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&haystack[at..at + 8]);
    u64::from_le_bytes(bytes)
}

/// A needle byte to compare against haystack bytes, eight at a time.
struct BytePattern {
    key: u8,
    /// Bit 0x20 for a lowercase letter when case is ignored: setting it maps
    /// exactly the letter and its uppercase form onto the key.
    fold: u8,
}

impl BytePattern {
    fn new(needle: &Needle, key: u32) -> Self {
        let key = u8::try_from(key).unwrap_or(u8::MAX);
        let fold = if needle.ignore_case && key.is_ascii_lowercase() {
            0x20
        } else {
            0
        };
        Self { key, fold }
    }

    fn matches(&self, byte: u8) -> bool {
        byte | self.fold == self.key
    }

    /// The high bit of each byte of `word` that matches, and no other bit.
    fn match_bits(&self, word: u64) -> u64 {
        const LOW_BITS: u64 = u64::from_le_bytes([0x7f; 8]);
        let diff = (word | u64::from_le_bytes([self.fold; 8])) ^ u64::from_le_bytes([self.key; 8]);
        !(((diff & LOW_BITS) + LOW_BITS) | diff | LOW_BITS)
    }
}

impl Unit for char {
    fn code(self) -> u32 {
        self.into()
    }

    fn lowercase(self) -> u32 {
        if self.is_ascii() {
            return self.to_ascii_lowercase().into();
        }
        let mut lower = self.to_lowercase();
        match (lower.next(), lower.next()) {
            (Some(c), None) => c.into(),
            _ => self.into(),
        }
    }
}

struct Needle {
    /// Units as typed.
    units: Box<[u32]>,
    /// Units as compared: lowercased when matching ignores case.
    keys: Box<[u32]>,
    ignore_case: bool,
}

impl Needle {
    fn new<U: Unit>(units: impl Iterator<Item = U>, ignore_case: bool) -> Self {
        let units: Vec<U> = units.collect();
        let mut needle = Self {
            units: units.iter().map(|unit| unit.code()).collect(),
            keys: Box::default(),
            ignore_case,
        };
        needle.keys = units.iter().map(|&unit| needle.key(unit)).collect();
        needle
    }

    fn key<U: Unit>(&self, unit: U) -> u32 {
        if self.ignore_case {
            unit.lowercase()
        } else {
            unit.code()
        }
    }
}

/// A needle unit matched at haystack position `pos`, with the best score of
/// the alignments of the needle so far that end on it.
#[derive(Clone, Copy)]
struct Hit {
    pos: usize,
    score: u16,
}

/// The span of a haystack that alignments of the whole needle can cover:
/// from the first occurrence of the needle's first unit to the last
/// occurrence of its last unit.
#[derive(Default)]
struct Window {
    /// Leftmost position each needle unit can match: the greedy alignment
    /// from the start.
    first: Vec<usize>,
    /// Rightmost position each needle unit can match: the greedy alignment
    /// from the end.
    last: Vec<usize>,
    /// Hits of the previous needle unit, by position.
    above: Vec<Hit>,
    /// Hits of the needle unit being aligned, by position.
    hits: Vec<Hit>,
}

impl Window {
    /// Find the window of `haystack`, or `None` when the needle is not a
    /// subsequence of it.
    fn load<U: Unit>(&mut self, needle: &Needle, haystack: &[U]) -> Option<()> {
        self.first.clear();
        let mut pos = 0;
        for &key in &needle.keys {
            pos += U::find(needle, &haystack[pos..], key)?;
            self.first.push(pos);
            pos += 1;
        }
        self.last.clear();
        let mut end = haystack.len();
        for &key in needle.keys.iter().rev() {
            end = U::rfind(needle, &haystack[..end], key)?;
            self.last.push(end);
        }
        self.last.reverse();
        Some(())
    }

    fn width(&self) -> usize {
        self.last[self.last.len() - 1] + 1 - self.first[0]
    }

    /// Best Smith-Waterman alignment score of the whole needle.
    ///
    /// Only matched units score, so the alignment matrix stays sparse: one
    /// row of hits per needle unit, between that unit's `first` and `last`.
    /// A hit extends the best alignment of the previous unit that ends right
    /// before it, either on a hit there or in a gap after an earlier one.
    fn align<U: Unit>(&mut self, needle: &Needle, haystack: &[U]) -> u16 {
        self.above.clear();
        for (i, (&key, &unit)) in needle.keys.iter().zip(&needle.units).enumerate() {
            self.hits.clear();
            let mut above = Above::new(&self.above);
            let end = self.last[i] + 1;
            let mut pos = self.first[i];
            while let Some(skipped) = U::find(needle, &haystack[pos..end], key) {
                pos += skipped;
                let hay = haystack[pos];
                let before = if i == 0 { 0 } else { above.score_at(pos - 1) };
                let case = if hay.code() == unit {
                    MATCHING_CASE_BONUS
                } else {
                    0
                };
                self.hits.push(Hit {
                    pos,
                    score: before.saturating_add(MATCH_SCORE + bonus(haystack, pos) + case),
                });
                pos += 1;
            }
            std::mem::swap(&mut self.above, &mut self.hits);
        }
        self.above.iter().map(|hit| hit.score).max().unwrap_or(0)
    }

    /// Score of the leftmost alignment, for windows too wide to align.
    fn greedy<U: Unit>(&self, needle: &Needle, haystack: &[U]) -> u16 {
        let mut score = 0u16;
        let mut next = self.first[0];
        for (&pos, &unit) in self.first.iter().zip(&needle.units) {
            score = score.saturating_add(MATCH_SCORE);
            if pos > next {
                score = score.saturating_sub(gap_penalty(pos - next));
            }
            if haystack[pos].code() == unit {
                score = score.saturating_add(MATCHING_CASE_BONUS);
            }
            score = score.saturating_add(bonus(haystack, pos));
            next = pos + 1;
        }
        score
    }
}

/// Scores alignments of the previous needle unit at increasing positions.
struct Above<'a> {
    /// Hits not yet left of the scored position.
    hits: &'a [Hit],
    /// Best `score + GAP_EXTEND_PENALTY * pos` over the hits passed so far.
    /// Gaps cost the same per skipped unit after the first, so the hit with
    /// the best such key leaves the best score at every later position.
    best_passed: Option<i64>,
}

impl<'a> Above<'a> {
    fn new(hits: &'a [Hit]) -> Self {
        Self {
            hits,
            best_passed: None,
        }
    }

    /// Best score of the alignments that end at `pos`, on a hit or in a gap
    /// after one. `pos` must not decrease between calls.
    fn score_at(&mut self, pos: usize) -> u16 {
        while let Some((hit, rest)) = self.hits.split_first() {
            if hit.pos >= pos {
                break;
            }
            let key = i64::from(hit.score) + i64::from(GAP_EXTEND_PENALTY) * hit.pos as i64;
            self.best_passed = self.best_passed.max(Some(key));
            self.hits = rest;
        }
        let on_hit = match self.hits.first() {
            Some(hit) if hit.pos == pos => hit.score,
            _ => 0,
        };
        let in_gap = self.best_passed.map_or(0, |best| {
            let score = best
                - i64::from(GAP_OPEN_PENALTY)
                - i64::from(GAP_EXTEND_PENALTY) * (pos as i64 - 1);
            u16::try_from(score.max(0)).unwrap_or(u16::MAX)
        });
        on_hit.max(in_gap)
    }
}

/// Penalty for skipping `skipped` units, at least one: the first opens the
/// gap, the rest extend it.
fn gap_penalty(skipped: usize) -> u16 {
    let extends = u16::try_from(skipped - 1).unwrap_or(u16::MAX);
    GAP_OPEN_PENALTY.saturating_add(GAP_EXTEND_PENALTY.saturating_mul(extends))
}

/// Bonus for matching the unit at `pos`.
fn bonus<U: Unit>(haystack: &[U], pos: usize) -> u16 {
    let Some(prev) = pos.checked_sub(1) else {
        return PREFIX_BONUS;
    };
    let (prev, code) = (haystack[prev].code(), haystack[pos].code());
    let mut bonus = 0;
    if is_ascii_upper(code) && is_ascii_lower(prev) {
        bonus += CAPITALIZATION_BONUS;
    }
    if is_delimiter(prev) && !is_delimiter(code) {
        bonus += DELIMITER_BONUS;
    }
    bonus
}

fn is_ascii_upper(code: u32) -> bool {
    (u32::from(b'A')..=u32::from(b'Z')).contains(&code)
}

fn is_ascii_lower(code: u32) -> bool {
    (u32::from(b'a')..=u32::from(b'z')).contains(&code)
}

/// ASCII punctuation, whitespace and controls. Non-ASCII is never a
/// delimiter.
fn is_delimiter(code: u32) -> bool {
    u8::try_from(code).is_ok_and(|b| b.is_ascii() && !b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, haystack: &str) -> Option<u16> {
        Matcher::new(query, CaseMatching::Smart).score(haystack)
    }

    #[test]
    fn byte_scans_find_the_first_and_last_match_at_any_offset() {
        let needle = Needle::new("a".bytes(), true);
        let key = u32::from(b'a');
        for len in 0..24 {
            let mut haystack = vec![b'`'; len];
            assert_eq!(u8::find(&needle, &haystack, key), None, "len {len}");
            assert_eq!(u8::rfind(&needle, &haystack, key), None, "len {len}");
            for first in 0..len {
                for last in first..len {
                    haystack.fill(b'A' - 1);
                    haystack[first] = b'A';
                    haystack[last] = b'a';
                    let found = (
                        u8::find(&needle, &haystack, key),
                        u8::rfind(&needle, &haystack, key),
                    );
                    assert_eq!(found, (Some(first), Some(last)), "len {len}");
                }
            }
        }
    }

    #[test]
    fn matches_subsequences_only() {
        assert!(score("abc", "xaxbxcx").is_some());
        assert!(score("abc", "cba").is_none());
        assert!(score("abc", "ab").is_none());
        assert_eq!(score("", "anything"), Some(0));
    }

    #[test]
    fn contiguous_beats_scattered() {
        assert!(score("abc", "xabcx") > score("abc", "xaxbxcx"));
    }

    #[test]
    fn one_long_gap_beats_repeated_gaps() {
        assert!(score("abc", "a111bc") > score("abc", "a1b1c"));
    }

    #[test]
    fn delimiter_and_capitalization_earn_bonuses() {
        assert!(score("b", "a-b") > score("b", "ab"));
        assert!(score("B", "fooBar") > score("B", "FOOBAR"));
    }

    #[test]
    fn matching_case_and_exact_match_earn_bonuses() {
        let mut ignore = Matcher::new("Ab", CaseMatching::Ignore);
        assert!(ignore.score("xAb") > ignore.score("xab"));
        assert!(score("src", "src") > score("src", "srcs"));
    }

    #[test]
    fn wide_windows_score_the_leftmost_alignment() {
        let haystack = format!("a{}bc", "x".repeat(2 * MAX_ALIGNED_LEN));
        let wide = score("abc", &haystack).unwrap();
        assert!(wide < score("abc", "axbc").unwrap());
        assert!(score("abd", &haystack).is_none());
    }

    #[test]
    fn non_ascii_queries_compare_chars() {
        assert!(score("é", "café").is_some());
        assert!(score("é", "cafe").is_none());
        assert!(score("É", "café").is_none());
        assert!(Matcher::new("É", CaseMatching::Ignore)
            .score("café")
            .is_some());
        assert!(score("日語", "日本語.md").is_some());
    }

    #[test]
    fn ascii_queries_skip_non_ascii_bytes() {
        assert!(score("cafe", "café").is_none());
        assert!(score("cf", "café 😀 fin").is_some());
        assert!(score("ab", "a😀b") < score("ab", "ab"));
    }
}
