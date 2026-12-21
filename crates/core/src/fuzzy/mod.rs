pub mod history;
pub(crate) mod label;
mod matcher;

pub use matcher::Matcher;

/// How letter case affects matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseMatching {
    /// Ignore case.
    Ignore,
    /// Ignore case unless the query contains an uppercase character.
    Smart,
    /// Require matching case.
    Respect,
}

/// Whether `casing` makes matching against `query` case-sensitive. Smart
/// case turns sensitive once the query contains an uppercase character.
pub fn respects_case(casing: CaseMatching, query: &str) -> bool {
    match casing {
        CaseMatching::Ignore => false,
        CaseMatching::Smart => query.chars().any(char::is_uppercase),
        CaseMatching::Respect => true,
    }
}

/// Fuzzy-match `text` against `query`. `None` = no match; lower = better.
/// One-off pair scoring; for many candidates use [`fuzzy_rank`].
pub fn fuzzy_score(text: &str, query: &str, casing: CaseMatching) -> Option<u32> {
    let _perf = smelt_perf::perf::begin("fuzzy:score");
    if query.is_empty() {
        return Some(0);
    }
    let score = Matcher::new(query, casing).score(text)?;
    Some((u16::MAX - score).into())
}

/// Rank `haystacks` against `query`. Returns indices into `haystacks` in
/// best-first order, with non-matches dropped; ties keep input order. Empty
/// query → identity order.
pub fn fuzzy_rank<S: AsRef<str>>(query: &str, haystacks: &[S], casing: CaseMatching) -> Vec<usize> {
    let _perf = smelt_perf::perf::begin("fuzzy:rank");
    if query.is_empty() {
        return (0..haystacks.len()).collect();
    }
    let mut matcher = Matcher::new(query, casing);
    let mut ranked: Vec<(u16, usize)> = haystacks
        .iter()
        .enumerate()
        .filter_map(|(index, haystack)| Some((matcher.score(haystack.as_ref())?, index)))
        .collect();
    ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, index)| index).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_prefix_wins() {
        let a = fuzzy_score("src/main.rs", "src", CaseMatching::Smart).unwrap();
        let b = fuzzy_score("crates/engine/src", "src", CaseMatching::Smart).unwrap();
        assert!(a < b, "prefix match should score better: {a} vs {b}");
    }

    #[test]
    fn shorter_path_wins() {
        let a = fuzzy_score("src/lib.rs", "src", CaseMatching::Smart).unwrap();
        let b = fuzzy_score("crates/engine/src/lib.rs", "src", CaseMatching::Smart).unwrap();
        assert!(a < b, "shorter match should score better: {a} vs {b}");
    }

    #[test]
    fn no_match() {
        assert!(fuzzy_score("hello", "xyz", CaseMatching::Smart).is_none());
    }

    #[test]
    fn empty_query_matches_all() {
        assert_eq!(fuzzy_score("anything", "", CaseMatching::Smart), Some(0));
    }

    #[test]
    fn boundary_match() {
        let a = fuzzy_score("Cargo.lock", "cl", CaseMatching::Smart).unwrap();
        let b = fuzzy_score("crates/engine/lib.rs", "cl", CaseMatching::Smart).unwrap();
        assert!(a < b, "shorter boundary match should win: {a} vs {b}");
    }

    #[test]
    fn word_boundary_beats_mid_word() {
        assert_eq!(
            fuzzy_rank("fb", &["fabric.rs", "foo_bar.rs"], CaseMatching::Smart),
            [1, 0]
        );
        assert_eq!(
            fuzzy_rank(
                "wc",
                &["swatch.rs", "WidgetController.tsx"],
                CaseMatching::Smart
            ),
            [1, 0]
        );
    }

    #[test]
    fn exact_match_ranks_first() {
        assert_eq!(
            fuzzy_rank("main", &["main.rs", "domain", "main"], CaseMatching::Smart),
            [2, 0, 1]
        );
    }

    #[test]
    fn ties_keep_input_order() {
        assert_eq!(
            fuzzy_rank("x", &["ax", "bx", "cx"], CaseMatching::Smart),
            [0, 1, 2]
        );
    }

    #[test]
    fn empty_query_ranks_in_input_order() {
        assert_eq!(fuzzy_rank("", &["b", "a"], CaseMatching::Smart), [0, 1]);
    }

    #[test]
    fn non_ascii_haystacks_rank_without_panicking() {
        let haystacks = [
            "café/crème.md",
            "日本語/読む.rs",
            "😀/emoji.txt",
            "e\u{301}cole",
        ];
        assert_eq!(fuzzy_rank("e", &haystacks, CaseMatching::Smart), [3, 2, 0]);
        assert_eq!(fuzzy_rank("crème", &haystacks, CaseMatching::Smart), [0]);
        assert_eq!(fuzzy_rank("読", &haystacks, CaseMatching::Smart), [1]);
        assert_eq!(fuzzy_rank("CAFÉ", &haystacks, CaseMatching::Ignore), [0]);
    }

    #[test]
    fn smart_case_ignores_case_for_lowercase_queries() {
        let haystacks = ["README.md", "readme.rs", "src/main.rs"];
        assert_eq!(
            fuzzy_rank("readme", &haystacks, CaseMatching::Smart).len(),
            2
        );
    }

    #[test]
    fn smart_case_respects_case_once_query_has_uppercase() {
        let haystacks = ["README.md", "readme.rs", "src/main.rs"];
        assert_eq!(
            fuzzy_rank("README", &haystacks, CaseMatching::Smart),
            vec![0]
        );
        assert!(fuzzy_score("readme.rs", "README", CaseMatching::Smart).is_none());
    }

    #[test]
    fn ignore_case_matches_regardless_of_query_case() {
        assert!(fuzzy_score("readme.rs", "README", CaseMatching::Ignore).is_some());
    }

    #[test]
    fn respect_case_applies_to_lowercase_queries() {
        assert!(fuzzy_score("README.md", "readme", CaseMatching::Respect).is_none());
    }

    #[test]
    fn respects_case_follows_casing_mode() {
        assert!(!respects_case(CaseMatching::Smart, "readme"));
        assert!(respects_case(CaseMatching::Smart, "ReadMe"));
        assert!(!respects_case(CaseMatching::Ignore, "README"));
        assert!(respects_case(CaseMatching::Respect, "readme"));
    }
}
