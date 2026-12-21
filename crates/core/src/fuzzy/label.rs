//! Matching short labels and names. A loose match must be explainable by
//! one word or by the complete initials of a name.

use std::ops::Range;

use smelt_transcript::code_search::Pattern;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Rank {
    Abbreviation = 1,
    Contains,
    Prefix,
    Exact,
}

pub(crate) struct Query {
    text: String,
    words: Vec<String>,
    literal: Pattern,
    terms: Option<Pattern>,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '-' | '_'))
        .filter(|s| !s.is_empty())
}

impl Query {
    pub(crate) fn new(query: &str) -> Option<Self> {
        let text = query.to_lowercase();
        let words: Vec<_> = words(&text).map(str::to_owned).collect();
        let terms = if words.len() > 1 {
            Some(Pattern::words(&words.join(" ")).ok()?)
        } else {
            None
        };
        Some(Self {
            text,
            words,
            literal: Pattern::ignoring_case(query).ok()?,
            terms,
        })
    }

    pub(crate) fn literal_rank(&self, field: &str) -> Option<Rank> {
        let lower = field.to_lowercase();
        let multi = self.words.len() > 1;
        if lower == self.text || (multi && words(&lower).eq(&self.words)) {
            Some(Rank::Exact)
        } else if lower.starts_with(&self.text) {
            Some(Rank::Prefix)
        } else if lower.contains(&self.text)
            || (multi && self.words.iter().all(|word| lower.contains(word)))
        {
            Some(Rank::Contains)
        } else {
            None
        }
    }

    pub(crate) fn rank(&self, field: &str, location: bool) -> Option<Rank> {
        self.literal_rank(field).or_else(|| {
            self.abbreviation(field, location)
                .map(|_| Rank::Abbreviation)
        })
    }

    // Allow complete initials (rp for resume-picker), or a tight shorthand
    // starting at a word boundary (rsm for resume). Never span title words.
    fn abbreviation(&self, field: &str, location: bool) -> Option<Range<usize>> {
        let q = &self.text;
        if q.len() < 2 || !q.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        if location
            && words(field)
                .filter_map(|s| s.chars().next())
                .filter(|c| c.is_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .eq(q.chars())
        {
            return Some(0..field.len());
        }
        abbreviation(field, q, false)
    }

    pub(crate) fn highlights(&self, field: &str, location: bool) -> Vec<Range<usize>> {
        let hits = self.literal.find_graphemes(field);
        if !hits.is_empty() {
            return hits;
        }
        if let Some(terms) = &self.terms {
            return if self.literal_rank(field).is_some() {
                terms.find_graphemes(field)
            } else {
                Vec::new()
            };
        }
        self.abbreviation(field, location).into_iter().collect()
    }
}

/// When a fuzzy path hit is explained by a single component, mark that
/// component as a unit. Prefer the basename over an ancestor directory.
pub(crate) fn path_component(path: &str, matcher: &mut super::Matcher) -> Option<Range<usize>> {
    let mut end = path.len();
    for component in path.rsplit('/') {
        let start = end - component.len();
        if matcher.score(component).is_some() {
            return Some(start..end);
        }
        end = start.saturating_sub(1);
    }
    None
}

/// A shorthand starts at the first letter and covers at least half of a
/// single token. Return the whole token, never scattered letter ranges.
pub(crate) fn abbreviation(field: &str, query: &str, respect_case: bool) -> Option<Range<usize>> {
    if query.len() < 3 || !query.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let mut offset = 0;
    for token in field.split_inclusive(char::is_whitespace) {
        let start = offset;
        offset += token.len();
        let word = token.trim_end();
        let mut letters = word.bytes().filter(u8::is_ascii_alphanumeric).map(|b| {
            if respect_case {
                b
            } else {
                b.to_ascii_lowercase()
            }
        });
        if letters.next() != query.bytes().next() || letters.clone().count() >= query.len() * 2 {
            continue;
        }
        if query.bytes().skip(1).all(|b| letters.any(|c| c == b)) {
            return Some(start..start + word.len());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_paths_prefer_a_whole_filename_to_scattered_letters() {
        use crate::fuzzy::{CaseMatching, Matcher};
        let mut matcher = Matcher::new("ffrs", CaseMatching::Smart);
        assert_eq!(
            path_component("foo/forms/file_finder.rs", &mut matcher),
            Some(10..24)
        );
        assert_eq!(path_component("foo/forms/lib.rs", &mut matcher), None);
    }

    #[test]
    fn checkout_names_accept_words_initials_and_compact_spellings() {
        let name = "resume-picker";
        for (query, rank) in [
            ("Resume Picker", Rank::Exact),
            ("resume_picker", Rank::Exact),
            ("picker resume", Rank::Contains),
            ("res", Rank::Prefix),
            ("rp", Rank::Abbreviation),
            ("resumepicker", Rank::Abbreviation),
            ("rsmpkr", Rank::Abbreviation),
        ] {
            let q = Query::new(query).unwrap();
            assert_eq!(q.rank(name, true), Some(rank), "{query}");
            assert!(!q.highlights(name, true).is_empty(), "{query}");
        }
        let q = Query::new("resume picker").unwrap();
        assert_eq!(q.highlights("⎇ resume-picker", true), [4..10, 11..17]);
        assert!(q.highlights("resume", false).is_empty());
        assert_eq!(Query::new("ui").unwrap().rank("Update input", false), None);
        assert_eq!(
            Query::new("cat")
                .unwrap()
                .rank("Change account settings", false),
            None
        );
    }
}
