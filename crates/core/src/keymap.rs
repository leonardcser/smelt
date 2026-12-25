//! Canonical key tokens and multi-key chord matching.

/// A binding can be both exact and a prefix. If the exact handler declines,
/// the dispatcher keeps the prefix for the next key.
#[derive(Debug, PartialEq, Eq)]
pub struct ChordMatch {
    pub skipped: usize,
    pub sequence: String,
    pub exact: bool,
    pub longer: bool,
}

/// Find the longest suffix of `tokens` that is a binding or starts one,
/// without running any handlers.
pub fn match_chord(
    tokens: &[String],
    mut lookup: impl FnMut(&str) -> (bool, bool),
) -> Option<ChordMatch> {
    for skipped in 0..tokens.len() {
        let sequence = tokens[skipped..].concat();
        let (exact, longer) = lookup(&sequence);
        if exact || longer {
            return Some(ChordMatch {
                skipped,
                sequence,
                exact,
                longer,
            });
        }
    }
    None
}

/// Return true when `prefix` matches the start of `sequence` on canonical chord
/// token boundaries.
///
/// Canonical Lua keymap strings concatenate tokens: printable characters are
/// single character tokens (`a`, `<`, `é`) while named keys are bracket tokens
/// (`<Esc>`, `<F1>`). A raw string prefix check would treat printable `<` as a
/// prefix of every named key. This keeps those token forms distinct.
pub fn chord_sequence_starts_with(sequence: &str, prefix: &str) -> bool {
    let mut seq_at = 0;
    let mut prefix_at = 0;

    while prefix_at < prefix.len() {
        let Some(seq_len) = next_chord_token_len(sequence, seq_at) else {
            return false;
        };
        let Some(prefix_len) = next_chord_token_len(prefix, prefix_at) else {
            return false;
        };
        let seq_end = seq_at + seq_len;
        let prefix_end = prefix_at + prefix_len;
        if sequence[seq_at..seq_end] != prefix[prefix_at..prefix_end] {
            return false;
        }
        seq_at = seq_end;
        prefix_at = prefix_end;
    }

    true
}

/// The tokens of chord sequence `s`: single characters, and bracketed keys
/// such as `<C-x>`. A `>` right after a modifier is the key, so `<M->>` is
/// one token.
pub fn chord_tokens(s: &str) -> impl Iterator<Item = &str> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let len = next_chord_token_len(s, at)?;
        let token = &s[at..at + len];
        at += len;
        Some(token)
    })
}

fn next_chord_token_len(s: &str, at: usize) -> Option<usize> {
    let rest = s.get(at..)?;
    let first = rest.chars().next()?;
    if first == '<' {
        let bytes = rest.as_bytes();
        for i in 1..bytes.len() {
            if bytes[i] != b'>' {
                continue;
            }
            let key_is_gt = i >= 3
                && bytes[i - 1] == b'-'
                && !matches!(bytes[i - 2], b'-' | b'<')
                && bytes.get(i + 1) == Some(&b'>');
            if !key_is_gt {
                return Some(i + 1);
            }
        }
    }
    Some(first.len_utf8())
}

/// Format an internal canonical chord sequence for user-facing introspection.
pub fn display_chord_sequence(chord: &str) -> String {
    chord_tokens(chord)
        .map(|token| match token {
            " " => "<space>",
            "<" => "<lt>",
            _ => token,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_prefers_the_longest_live_suffix() {
        let tokens = ["<F8>".to_owned(), "é".to_owned(), "x".to_owned()];
        let full = match_chord(&tokens, |seq| (seq == "éx", seq == "<F8>éx")).unwrap();
        assert_eq!(full.skipped, 0);
        assert!(!full.exact && full.longer);
        let suffix = match_chord(&tokens, |seq| (seq == "éx", seq == "éx")).unwrap();
        assert_eq!(suffix.skipped, 1);
        assert_eq!(suffix.sequence, "éx");
        assert!(suffix.exact && suffix.longer);
        let last = match_chord(&tokens, |seq| (seq == "x", false)).unwrap();
        assert_eq!(last.skipped, 2);
        assert_eq!(match_chord(&tokens, |seq| (seq == "é", false)), None);
    }

    #[test]
    fn chord_sequence_prefix_respects_named_key_boundaries() {
        assert!(chord_sequence_starts_with("<Esc><Esc>", "<Esc>"));
        assert!(!chord_sequence_starts_with("<Esc><Esc>", "<"));
        assert!(chord_sequence_starts_with("abc", "a"));
        assert!(chord_sequence_starts_with("é<Esc>", "é"));
        assert!(!chord_sequence_starts_with("é<Esc>", "é<"));
    }
}
