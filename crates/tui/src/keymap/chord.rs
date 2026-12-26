//! Chords: their canonical form, their labels, and matching keys typed one
//! after the other.

/// A binding can be both exact and a prefix. If the exact handler declines,
/// the dispatcher keeps the prefix for the next key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ChordMatch {
    pub(crate) skipped: usize,
    pub(crate) sequence: String,
    pub(crate) exact: bool,
    pub(crate) longer: bool,
}

/// Find the longest suffix of `tokens` that is a binding or starts one,
/// without running any handlers.
pub(crate) fn match_chord(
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
pub(crate) fn chord_sequence_starts_with(sequence: &str, prefix: &str) -> bool {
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
pub(crate) fn chord_tokens(s: &str) -> impl Iterator<Item = &str> {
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
pub(crate) fn display_chord_sequence(chord: &str) -> String {
    chord_tokens(chord)
        .map(|token| match token {
            " " => "<space>",
            "<" => "<lt>",
            _ => token,
        })
        .collect()
}

/// Format a `crossterm::KeyEvent` into an nvim-style chord string
/// (`<C-g>`, `<S-Tab>`, `<M-x>`, `<D-z>` for Cmd, printable `j`, etc).
/// The result is the lookup key for `smelt.keymap.set`. Returns `None` for unrecognized chords.
pub(crate) fn chord_string(key: crossterm::event::KeyEvent) -> Option<String> {
    use crossterm::event::{KeyCode, KeyModifiers as M};
    let mods = key.modifiers;
    let has_ctrl = mods.contains(M::CONTROL);
    let has_alt = mods.contains(M::ALT);
    let has_super = mods.contains(M::SUPER);
    // Terminals report Shift-Tab as `BackTab`, with or without the modifier.
    let has_shift = mods.contains(M::SHIFT) || key.code == KeyCode::BackTab;
    let base = match key.code {
        // Shift folds into a letter: some terminals report Shift+z as `z`.
        KeyCode::Char(c) if has_shift => c.to_uppercase().to_string(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Tab => "Tab".to_string(),
        KeyCode::BackTab => "Tab".to_string(),
        KeyCode::Enter => "CR".to_string(),
        KeyCode::Esc => "Esc".to_string(),
        KeyCode::Backspace => "BS".to_string(),
        KeyCode::Delete => "Del".to_string(),
        KeyCode::Up => "Up".to_string(),
        KeyCode::Down => "Down".to_string(),
        KeyCode::Left => "Left".to_string(),
        KeyCode::Right => "Right".to_string(),
        KeyCode::Home => "Home".to_string(),
        KeyCode::End => "End".to_string(),
        KeyCode::PageUp => "PageUp".to_string(),
        KeyCode::PageDown => "PageDown".to_string(),
        KeyCode::F(n) => format!("F{n}"),
        KeyCode::Insert => "Insert".to_string(),
        _ => return None,
    };
    let is_named = !matches!(key.code, KeyCode::Char(_));
    if !has_ctrl && !has_alt && !has_super && !is_named {
        // Plain printable char - no angle-bracket wrap.
        return Some(base);
    }
    let mut prefix = String::new();
    if has_ctrl {
        prefix.push_str("C-");
    }
    if has_alt {
        prefix.push_str("M-");
    }
    if has_super {
        prefix.push_str("D-");
    }
    if has_shift && is_named {
        prefix.push_str("S-");
    }
    Some(format!("<{prefix}{base}>"))
}

fn key_modifier(name: &str) -> Option<crossterm::event::KeyModifiers> {
    use crossterm::event::KeyModifiers;
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "c" => Some(KeyModifiers::CONTROL),
        "alt" | "a" | "meta" | "m" => Some(KeyModifiers::ALT),
        "cmd" | "super" | "d" => Some(KeyModifiers::SUPER),
        "shift" | "s" => Some(KeyModifiers::SHIFT),
        _ => None,
    }
}

/// Parse a plugin key spec into a [`smelt_edit::KeyBind`].
/// Accepts shorthand (`"c-j"`, `"s-tab"`, `"enter"`) and canonical bracket form
/// (`"<C-r>"`, `"<S-Tab>"`). Modifiers separate with `-`; case-insensitive.
/// Returns `None` for unknown keys.
pub(crate) fn parse_keybind(spec: &str) -> Option<smelt_edit::KeyBind> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let raw = spec.trim();
    if raw.is_empty() {
        return None;
    }
    let raw = raw
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw);
    let parts = if raw == "-" {
        None
    } else if let Some(prefix) = raw.strip_suffix("--") {
        Some((prefix, "-"))
    } else {
        raw.rsplit_once('-')
    };
    let (mods, name) = match parts {
        Some((prefix, name)) => {
            let mut mods = KeyModifiers::NONE;
            for part in prefix.split('-') {
                mods |= key_modifier(part)?;
            }
            (mods, name)
        }
        None => (KeyModifiers::NONE, raw),
    };
    let code = match name.to_ascii_lowercase().as_str() {
        "bs" | "backspace" => KeyCode::Backspace,
        "tab" => {
            if mods.contains(KeyModifiers::SHIFT) {
                return Some(smelt_edit::KeyBind::new(
                    KeyCode::BackTab,
                    mods - KeyModifiers::SHIFT,
                ));
            }
            KeyCode::Tab
        }
        "del" | "delete" => KeyCode::Delete,
        "enter" | "return" | "cr" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "space" => KeyCode::Char(' '),
        "lt" => KeyCode::Char('<'),
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        s if s.len() > 1 && s.starts_with('f') && s[1..].chars().all(|c| c.is_ascii_digit()) => {
            let n: u8 = s[1..].parse().ok()?;
            if !(1..=12).contains(&n) {
                return None;
            }
            KeyCode::F(n)
        }
        s if s.chars().count() == 1 => KeyCode::Char(name.chars().next().unwrap()),
        _ => return None,
    };
    Some(smelt_edit::KeyBind::new(code, mods))
}

/// Canonicalize a chord string to the nvim angle-bracket form `chord_string` produces.
/// Accepts shorthand and already-canonical input. Returns `None` for unknown keys.
pub(crate) fn canonicalize_chord(chord: &str) -> Option<String> {
    use crossterm::event::KeyEvent;
    let kb = parse_keybind(chord)?;
    chord_string(KeyEvent::new(kb.code, kb.mods))
}

/// Canonicalize a chord sequence (one or more tokens: `<...>` or single printable chars)
/// and expand `<leader>` tokens to `leader` when provided.
pub(crate) fn canonicalize_chord_sequence(input: &str, leader: Option<&str>) -> Option<String> {
    if !input.contains('<') {
        if let Some(single) = canonicalize_chord(input) {
            return Some(single);
        }
        // Malformed modifier shorthand is not a sequence of literal characters.
        if input
            .trim()
            .split_once('-')
            .is_some_and(|(prefix, _)| key_modifier(prefix).is_some())
        {
            return None;
        }
    }
    let tokens = tokenize_chord_spec(input)?;
    let mut out = String::new();
    for tok in tokens {
        if tok.eq_ignore_ascii_case("<leader>") {
            out.push_str(leader?);
        } else {
            let canonical = canonicalize_chord(&tok)?;
            out.push_str(&canonical);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Format a canonical chord sequence as a short hint label, the form tips and
/// footers use: `<C-r>` is `ctrl+r`, `<M-S-Tab>` is `alt+shift+tab` and `<CR>`
/// is `enter`. Plain characters run together, so `cc` stays `cc`; named keys
/// are separated by spaces.
pub(crate) fn label_chord_sequence(chord: &str) -> String {
    let mut out = String::new();
    let mut last_plain = false;
    for token in chord_tokens(chord) {
        let bracketed = token
            .strip_prefix('<')
            .and_then(|inner| inner.strip_suffix('>'))
            .filter(|inner| !inner.is_empty());
        let (label, plain) = match bracketed {
            Some(inner) => (label_key(inner), false),
            None if token == " " => ("space".to_string(), false),
            None => (token.to_string(), true),
        };
        let joins_previous = out.is_empty() || plain && last_plain;
        if !joins_previous {
            out.push(' ');
        }
        out.push_str(&label);
        last_plain = plain;
    }
    out
}

/// Label one bracketed key such as `C-M-x` or `PageUp`.
fn label_key(inner: &str) -> String {
    let mut rest = inner;
    let mut out = String::new();
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
        let modifier = match &rest[..1] {
            "C" => "ctrl+",
            "M" => "alt+",
            "D" => "cmd+",
            "S" => "shift+",
            _ => break,
        };
        out.push_str(modifier);
        rest = &rest[2..];
    }
    let base = match rest {
        "CR" => "enter".to_string(),
        "BS" => "backspace".to_string(),
        "Del" => "delete".to_string(),
        "PageUp" => "pgup".to_string(),
        "PageDown" => "pgdn".to_string(),
        " " => "space".to_string(),
        other if other.chars().count() > 1 => other.to_ascii_lowercase(),
        other => other.to_string(),
    };
    out.push_str(&base);
    out
}

/// Canonicalize a single leader key. `<leader>` is not accepted here because
/// leader expansion is only meaningful in registered keymap sequences.
pub(crate) fn canonicalize_leader(input: &str) -> Option<String> {
    if input.trim().eq_ignore_ascii_case("<leader>") {
        return None;
    }
    canonicalize_chord(input)
}

/// Split a chord-spec into individual tokens (`<...>` or single printable chars).
/// Whitespace between tokens is allowed. Returns `None` if the input is malformed.
fn tokenize_chord_spec(input: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    for token in chord_tokens(input) {
        if token.trim().is_empty() {
            continue;
        }
        if token.starts_with('<') && (token.len() < 3 || !token.ends_with('>')) {
            return None;
        }
        tokens.push(token.to_string());
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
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

    #[test]
    fn chord_labels_use_hint_names() {
        let label = label_chord_sequence;
        assert_eq!(label("<C-r>"), "ctrl+r");
        assert_eq!(label("<M-S-Tab>"), "alt+shift+tab");
        assert_eq!(
            canonicalize_chord_sequence("<S-Tab>", None).as_deref(),
            Some("<S-Tab>")
        );
        assert_eq!(label("<CR>"), "enter");
        assert_eq!(label("<PageDown>"), "pgdn");
        assert_eq!(label("cc"), "cc");
        assert_eq!(label("g<C-x>a"), "g ctrl+x a");
        assert_eq!(label(" x"), "space x");
    }

    #[test]
    fn keybind_f_is_a_character_unless_followed_by_function_number() {
        use crossterm::event::{KeyCode, KeyModifiers};
        for (spec, code, mods) in [
            ("f", KeyCode::Char('f'), KeyModifiers::NONE),
            ("F", KeyCode::Char('F'), KeyModifiers::NONE),
            ("ctrl-f", KeyCode::Char('f'), KeyModifiers::CONTROL),
            ("<C-f>", KeyCode::Char('f'), KeyModifiers::CONTROL),
            ("F12", KeyCode::F(12), KeyModifiers::NONE),
            ("<S-Left>", KeyCode::Left, KeyModifiers::SHIFT),
        ] {
            let binding = parse_keybind(spec).expect(spec);
            assert_eq!((binding.code, binding.mods), (code, mods), "{spec}");
        }
        assert!(parse_keybind("F13").is_none());
    }

    #[test]
    fn chord_string_formats_nvim_style() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as M};
        let ev = |code, mods| KeyEvent::new(code, mods);
        assert_eq!(
            chord_string(ev(KeyCode::Char('j'), M::NONE)).as_deref(),
            Some("j")
        );
        assert_eq!(
            chord_string(ev(KeyCode::Char('g'), M::CONTROL)).as_deref(),
            Some("<C-g>")
        );
        assert_eq!(
            chord_string(ev(KeyCode::Tab, M::SHIFT)).as_deref(),
            Some("<S-Tab>")
        );
        assert_eq!(
            chord_string(ev(KeyCode::Esc, M::NONE)).as_deref(),
            Some("<Esc>")
        );
        assert_eq!(
            chord_string(ev(KeyCode::Char('x'), M::ALT)).as_deref(),
            Some("<M-x>")
        );
        assert_eq!(
            chord_string(ev(KeyCode::Char('z'), M::SUPER)).as_deref(),
            Some("<D-z>")
        );
        // Terminals report Cmd+Shift+z as `z` or `Z` with shift.
        for code in [KeyCode::Char('z'), KeyCode::Char('Z')] {
            assert_eq!(
                chord_string(ev(code, M::SUPER | M::SHIFT)).as_deref(),
                Some("<D-Z>")
            );
        }
        assert_eq!(
            chord_string(ev(KeyCode::Char('a'), M::SHIFT)).as_deref(),
            Some("A")
        );
        assert_eq!(canonicalize_chord("cmd-z").as_deref(), Some("<D-z>"));
        assert_eq!(label_chord_sequence("<D-Z>"), "cmd+Z");
    }

    #[test]
    fn parse_keybind_handles_names_and_modifiers() {
        use crossterm::event::{KeyCode, KeyModifiers};
        assert_eq!(
            parse_keybind("enter"),
            Some(smelt_edit::KeyBind::new(KeyCode::Enter, KeyModifiers::NONE))
        );
        assert_eq!(
            parse_keybind("esc"),
            Some(smelt_edit::KeyBind::new(KeyCode::Esc, KeyModifiers::NONE))
        );
        assert_eq!(
            parse_keybind("c-j"),
            Some(smelt_edit::KeyBind::new(
                KeyCode::Char('j'),
                KeyModifiers::CONTROL
            ))
        );
        assert_eq!(
            parse_keybind("a-x"),
            Some(smelt_edit::KeyBind::new(
                KeyCode::Char('x'),
                KeyModifiers::ALT
            ))
        );
        // shift-tab collapses to BackTab with SHIFT removed so crossterm event matches.
        assert_eq!(
            parse_keybind("s-tab"),
            Some(smelt_edit::KeyBind::new(
                KeyCode::BackTab,
                KeyModifiers::NONE
            ))
        );
        assert_eq!(
            parse_keybind("k"),
            Some(smelt_edit::KeyBind::new(
                KeyCode::Char('k'),
                KeyModifiers::NONE
            ))
        );
        // Canonical bracket form also accepted.
        assert_eq!(
            parse_keybind("<Esc>"),
            Some(smelt_edit::KeyBind::new(KeyCode::Esc, KeyModifiers::NONE))
        );
        assert_eq!(
            parse_keybind("<C-r>"),
            Some(smelt_edit::KeyBind::new(
                KeyCode::Char('r'),
                KeyModifiers::CONTROL
            ))
        );
        assert_eq!(
            parse_keybind("<S-Tab>"),
            Some(smelt_edit::KeyBind::new(
                KeyCode::BackTab,
                KeyModifiers::NONE
            ))
        );
        assert_eq!(parse_keybind("bogus"), None);
        assert_eq!(parse_keybind("ctrl-nope"), None);
        assert_eq!(parse_keybind(""), None);
    }

    #[test]
    fn canonicalize_chord_folds_all_supported_forms() {
        assert_eq!(canonicalize_chord("c-r").as_deref(), Some("<C-r>"));
        assert_eq!(canonicalize_chord("C-r").as_deref(), Some("<C-r>"));
        assert_eq!(canonicalize_chord("<C-r>").as_deref(), Some("<C-r>"));
        assert_eq!(canonicalize_chord("<c-r>").as_deref(), Some("<C-r>"));
        assert_eq!(canonicalize_chord("enter").as_deref(), Some("<CR>"));
        assert_eq!(canonicalize_chord("<Enter>").as_deref(), Some("<CR>"));
        assert_eq!(canonicalize_chord("esc").as_deref(), Some("<Esc>"));
        assert_eq!(canonicalize_chord("s-tab").as_deref(), Some("<S-Tab>"));
        assert_eq!(canonicalize_chord("j").as_deref(), Some("j"));
        assert_eq!(canonicalize_chord("bogus"), None);
    }

    #[test]
    fn canonicalize_chord_sequence_expands_leader() {
        assert_eq!(
            canonicalize_chord_sequence("<leader>r", Some(" ")).as_deref(),
            Some(" r")
        );
        assert_eq!(
            canonicalize_chord_sequence("<Leader><C-r>", Some("\\")).as_deref(),
            Some("\\<C-r>")
        );
        assert_eq!(canonicalize_chord_sequence("<leader>r", None), None);
        assert_eq!(canonicalize_leader("<space>").as_deref(), Some(" "));
        assert_eq!(display_chord_sequence(" r"), "<space>r");
        assert_eq!(canonicalize_leader("<leader>"), None);
    }

    #[test]
    fn hyphen_bindings_round_trip_with_modifiers() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as M};
        for (spec, mods) in [
            ("-", M::NONE),
            ("<->", M::NONE),
            ("ctrl--", M::CONTROL),
            ("<C-->", M::CONTROL),
            ("alt--", M::ALT),
            ("<C-M-->", M::CONTROL | M::ALT),
        ] {
            assert_eq!(
                parse_keybind(spec),
                Some(smelt_edit::KeyBind::new(KeyCode::Char('-'), mods)),
                "{spec}"
            );
            assert_eq!(
                canonicalize_chord(spec),
                chord_string(KeyEvent::new(KeyCode::Char('-'), mods))
            );
        }
        for invalid in ["ctrl-", "--", "bogus--", "---"] {
            assert_eq!(parse_keybind(invalid), None, "{invalid}");
        }
    }
}
