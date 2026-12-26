//! Differential driver for checking prompt vim behavior against neovim.
//!
//! `dump_parity_cases` is ignored by default. It reads cases from the file named
//! by `SMELT_PARITY_CASES` and writes the outcomes to `SMELT_PARITY_OUT`, one
//! tab separated line per case. A script runs the same cases in `nvim --headless`
//! and diffs the two.
//!
//! Case line: `text<TAB>keys<TAB>line<TAB>col`. In `text` and `keys`, `\n` is a
//! newline, `\\` a backslash and `\t` a tab; `keys` also takes `<Esc>`, `<CR>`,
//! `<BS>`, `<Tab>`, `<lt>` and `<C-x>`. `line` is 1-based and `col` a 0-based
//! byte column.
//!
//! Result line: `text<TAB>line<TAB>col<TAB>register<TAB>mode<TAB>regtype`, where
//! `regtype` is `V` for a linewise register, `v` for a charwise one.

use super::*;
use crate::UndoHistory;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

fn unescape(field: &str) -> String {
    let mut out = String::new();
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

fn key_event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::empty(),
    }
}

fn parse_keys(keys: &str) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut rest = keys;
    while let Some(c) = rest.chars().next() {
        if c == '<' {
            if let Some(end) = rest.find('>') {
                let name = &rest[1..end];
                let event = match name {
                    "Esc" => Some(key_event(KeyCode::Esc, KeyModifiers::empty())),
                    "CR" => Some(key_event(KeyCode::Enter, KeyModifiers::empty())),
                    "BS" => Some(key_event(KeyCode::Backspace, KeyModifiers::empty())),
                    "Del" => Some(key_event(KeyCode::Delete, KeyModifiers::empty())),
                    "Tab" => Some(key_event(KeyCode::Tab, KeyModifiers::empty())),
                    "lt" => Some(key_event(KeyCode::Char('<'), KeyModifiers::empty())),
                    _ => name
                        .strip_prefix("C-")
                        .and_then(|k| k.chars().next())
                        .map(|k| key_event(KeyCode::Char(k), KeyModifiers::CONTROL)),
                };
                if let Some(event) = event {
                    out.push(event);
                    rest = &rest[end + 1..];
                    continue;
                }
            }
        }
        let modifiers = if c.is_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::empty()
        };
        out.push(key_event(KeyCode::Char(c), modifiers));
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// A prompt under vim: the state a window lends to the key handler, and the
/// parts of insert mode and screen motions the host does.
pub(super) struct Session {
    pub(super) buf: String,
    pub(super) cpos: usize,
    pub(super) attachments: Vec<smelt_buffer::attachment::Attachment>,
    pub(super) clipboard: Clipboard,
    history: UndoHistory,
    pub(super) mode: VimMode,
    curswant: Option<usize>,
    pub(super) vim_state: VimWindowState,
}

impl Session {
    pub(super) fn new(text: &str) -> Self {
        Self::with_clipboard(text, Clipboard::internal())
    }

    pub(super) fn with_clipboard(text: &str, clipboard: Clipboard) -> Self {
        Self {
            buf: text.to_string(),
            cpos: 0,
            attachments: Vec::new(),
            clipboard,
            history: UndoHistory::new(1000),
            mode: VimMode::Normal,
            curswant: None,
            vim_state: VimWindowState::default(),
        }
    }

    /// Press `keys`, written as in a case line.
    pub(super) fn keys(&mut self, keys: &str) {
        for key in parse_keys(keys) {
            self.press(key);
        }
    }

    fn ctx(&mut self) -> VimContext<'_> {
        VimContext {
            buf: AttachedTextMut::with_history(
                &mut self.buf,
                &mut self.attachments,
                &mut self.history,
            ),
            cpos: &mut self.cpos,
            clipboard: &mut self.clipboard,
            mode: &mut self.mode,
            curswant: &mut self.curswant,
            vim_state: &mut self.vim_state,
            now: std::time::Instant::now(),
        }
    }

    pub(super) fn press(&mut self, key: KeyEvent) -> Action {
        let action = handle_key(key, &mut self.ctx());
        if let Action::Screen(motion) = action {
            let target = self.screen_target(motion);
            finish_screen_motion(target, &mut self.ctx());
        }
        if action == Action::Passthrough && self.mode == VimMode::Insert {
            self.type_in_insert(key);
        }
        action
    }

    /// Every line is one row on screen, as in headless nvim with these short
    /// cases.
    fn screen_target(&mut self, motion: ScreenMotion) -> ScreenTarget {
        let buf = self.buf.as_str();
        let lines = buf.split('\n').count();
        let Some(row) = motion.visible_row(lines) else {
            let ScreenMotion::Rows(delta) = motion else {
                unreachable!("only gj and gk have no visible row");
            };
            let line = buf[..self.cpos].matches('\n').count() as isize;
            let (pos, want) = crate::text::vertical_move(buf, self.cpos, delta, self.curswant);
            self.curswant = Some(want);
            return ScreenTarget {
                pos,
                complete: (0..lines as isize).contains(&(line + delta)),
            };
        };
        let pos = buf
            .split('\n')
            .take(row)
            .map(|line| line.len() + 1)
            .sum::<usize>();
        ScreenTarget {
            pos,
            complete: true,
        }
    }

    /// Insert mode typing is the host's job; this does the plain cases.
    fn type_in_insert(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        let mut ctx = self.ctx();
        ctx.save_insert_undo();
        let cpos = *ctx.cpos;
        match key.code {
            KeyCode::Char(c) => {
                ctx.buf.insert(cpos, c);
                *ctx.cpos += c.len_utf8();
            }
            KeyCode::Enter => {
                ctx.buf.insert(cpos, '\n');
                *ctx.cpos += 1;
            }
            KeyCode::Backspace if cpos > 0 => {
                let prev = prev_grapheme_boundary(ctx.buf.as_str(), cpos);
                ctx.buf.replace_range(prev..cpos, "");
                *ctx.cpos = prev;
            }
            _ => {}
        }
    }
}

fn run_case(line: &str) -> String {
    let mut fields = line.split('\t');
    let text = unescape(fields.next().unwrap_or_default());
    let keys = unescape(fields.next().unwrap_or_default());
    let row: usize = fields.next().and_then(|f| f.parse().ok()).unwrap_or(1);
    let col: usize = fields.next().and_then(|f| f.parse().ok()).unwrap_or(0);
    let cpos = text
        .split('\n')
        .take(row.saturating_sub(1))
        .map(|l| l.len() + 1)
        .sum::<usize>()
        + col;
    let mut session = Session::new(&text);
    session.cpos = cpos;
    session.keys(&keys);
    let before = &session.buf[..session.cpos.min(session.buf.len())];
    let out_row = before.matches('\n').count() + 1;
    let out_col = before.len() - before.rfind('\n').map_or(0, |i| i + 1);
    // A linewise register holds its lines without a final newline; vim's
    // holds the newline, and keeps an empty line.
    let linewise = session.clipboard.kill_ring.is_linewise();
    let mut register = session.clipboard.kill_ring.current().text().to_string();
    if linewise {
        register.push('\n');
    }
    let regtype = match (register.is_empty(), linewise) {
        (true, _) => "",
        (false, true) => "V",
        (false, false) => "v",
    };
    let mode = match session.mode {
        VimMode::Insert => "i",
        VimMode::Normal => "n",
        VimMode::Visual => "v",
        VimMode::VisualLine => "V",
    };
    format!(
        "{}\t{out_row}\t{out_col}\t{}\t{mode}\t{regtype}",
        escape(&session.buf),
        escape(&register)
    )
}

#[test]
#[ignore = "driven by the nvim parity script"]
fn dump_parity_cases() {
    let (Ok(cases), Ok(out)) = (
        std::env::var("SMELT_PARITY_CASES"),
        std::env::var("SMELT_PARITY_OUT"),
    ) else {
        return;
    };
    let results = std::fs::read_to_string(cases)
        .expect("cases file")
        .lines()
        .map(|line| std::panic::catch_unwind(|| run_case(line)).unwrap_or_else(|_| "PANIC".into()))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(out, results).expect("write results");
}

/// Outcomes that need no neovim to check, so they run in CI. Each case is
/// `(text, keys, resulting text)`. A `|` marks the cursor: it starts at the
/// first byte when `text` has none, and goes unchecked when the result has none.
#[cfg(test)]
mod pinned {
    use super::*;

    type Case<'a> = (&'a str, &'a str, &'a str);

    fn split_cursor(marked: &str) -> (String, Option<usize>) {
        (marked.replacen('|', "", 1), marked.find('|'))
    }

    /// Run `cases` from Normal mode and require each to end in `mode`.
    #[track_caller]
    fn check_ending_in(mode: VimMode, cases: &[Case<'_>]) {
        for &(text, keys, expected) in cases {
            let label = format!("{keys:?} on {text:?}");
            let (start, cursor) = split_cursor(text);
            let mut session = Session::new(&start);
            session.cpos = cursor.unwrap_or(0);
            session.keys(keys);
            let (expected, cursor) = split_cursor(expected);
            assert_eq!(session.buf, expected, "text after {label}");
            if let Some(cursor) = cursor {
                assert_eq!(session.cpos, cursor, "cursor after {label}");
            }
            assert_eq!(
                smelt_buffer::text::snap_grapheme(&session.buf, session.cpos),
                session.cpos,
                "cursor is inside a character after {label}"
            );
            assert_eq!(session.mode, mode, "mode after {label}");
        }
    }

    #[track_caller]
    fn check(cases: &[Case<'_>]) {
        check_ending_in(VimMode::Normal, cases);
    }

    #[test]
    fn motions_move_the_cursor() {
        check(&[
            ("hello world foo", "w", "hello |world foo"),
            ("hello world foo", "ww", "hello world |foo"),
            ("one two three four", "2w", "one two |three four"),
            ("hello |world", "b", "|hello world"),
            ("hello world", "e", "hell|o world"),
            ("hello world", "$", "hello worl|d"),
            ("hello world", "$0", "|hello world"),
            ("aa\nbb", "$l", "a|a\nbb"),
            ("aa\nbb", "$lj0", "aa\n|bb"),
            ("aa\nbb", "$lj0h", "aa\n|bb"),
            ("aaa\nbbb\nccc", "j", "aaa\n|bbb\nccc"),
            ("aaa\nbbb\nccc", "jj", "aaa\nbbb\n|ccc"),
            ("aaa\nbbb\nccc", "jjk", "aaa\n|bbb\nccc"),
            ("aaa\nbbb\n|ccc", "gg", "|aaa\nbbb\nccc"),
            ("aaa\nbbb\n|ccc", "2G", "aaa\n|bbb\nccc"),
            ("aaa\nbbb\nccc", "G", "aaa\nbbb\n|ccc"),
            ("foo|(bar)baz", "%", "foo(bar|)baz"),
            ("foo(bar|)baz", "%", "foo|(bar)baz"),
            ("foo(bar)baz", "%", "foo(bar|)baz"),
        ]);
    }

    #[test]
    fn find_motions_repeat_in_both_directions() {
        check(&[
            ("hello world", "fo", "hell|o world"),
            ("hello world", "fo;", "hello w|orld"),
            ("hello world", "fo;,", "hell|o world"),
            ("hello world", "to", "hel|lo world"),
            ("abcxdefxghi", "tx", "ab|cxdefxghi"),
            ("abcxdefxghi", "tx;", "abcxde|fxghi"),
            ("abcabc", "tc", "a|bcabc"),
        ]);
    }

    #[test]
    fn vertical_motions_keep_the_wanted_column() {
        check(&[
            ("abcd|e\nf\nghijk", "j", "abcde\n|f\nghijk"),
            ("abcd|e\nf\nghijk", "jj", "abcde\nf\nghij|k"),
            ("abcd|e\nf\nghijk", "j0", "abcde\n|f\nghijk"),
            ("abcd|e\nf\nghijk", "j0j", "abcde\nf\n|ghijk"),
        ]);
    }

    #[test]
    fn insert_commands_place_the_cursor() {
        check_ending_in(
            VimMode::Insert,
            &[
                ("abc", "A", "abc|"),
                ("hello", "o", "hello\n|"),
                ("aaa\n|bbb", "O", "aaa\n|\nbbb"),
            ],
        );
        check(&[
            ("abc", "A<Esc>", "ab|c"),
            ("hello", "i<Esc>", "|hello"),
            ("hello", "o<Esc>", "hello\n|"),
            ("hello", "o<Esc>k", "|hello\n"),
            ("hello", "o<Esc>kj", "hello\n|"),
        ]);
    }

    #[test]
    fn change_commands_end_in_insert() {
        check_ending_in(
            VimMode::Insert,
            &[
                ("hello world", "cw", " world"),
                ("hello|   world", "cw", "helloworld"),
                ("abc", "s", "bc"),
                ("a\n  |bb\nc", "cc", "a\n  \nc"),
                ("hello world", "vec", " world"),
                ("hello world", "ves", " world"),
                ("aaa\n|bbb\nccc", "Vc", "aaa\n\nccc"),
                ("aaa\n|bbb\nccc", "vlS", "aaa\n\nccc"),
            ],
        );
        // `cc` takes the line with its indent.
        check(&[("a\n  |bb\nc", "cc<Esc>p", "a\n\n  bb\nc")]);
    }

    #[test]
    fn insert_counts_and_dot_repeat_replay_the_typed_text() {
        check(&[
            ("a", "3ix<Esc>", "xxxa"),
            ("a", "3ox<Esc>", "a\nx\nx\nx"),
            ("a", "2Ax<Esc>", "axx"),
            ("a b", "ix<Esc>.", "xxa b"),
            ("one two three", "cwab<Esc>", "ab two three"),
            ("one two three", "cwab<Esc>w.", "ab ab three"),
        ]);
    }

    #[test]
    fn undo_takes_back_one_command_at_a_time() {
        check(&[
            ("hello world", "dwu", "hello world"),
            ("hello world", "dwu<C-r>", "world"),
            ("hello world", "vedu", "hello world"),
            ("", "iabc<Esc>", "abc"),
            ("", "iabc<Esc>u", ""),
            ("hello world", "cwhi<Esc>", "hi world"),
            ("hello world", "cwhi<Esc>u", "hello world"),
            ("a\nb", ">j", "  a\n  b"),
            ("a\nb", ">ju", "a\nb"),
        ]);
    }

    #[test]
    fn del_deletes_like_x_in_normal_and_visual() {
        check(&[
            ("abc", "<Del>", "bc"),
            ("abc", "2<Del>", "abc"),
            ("abc", "12<Del>x", "bc"),
            ("abc", "<Del>.", "c"),
            ("abc", "vl<Del>", "c"),
        ]);
    }

    #[test]
    fn deletes_take_counts_and_motions() {
        check(&[
            ("hello world", "dw", "|world"),
            ("one two three four", "2dw", "three four"),
            ("hello", "dd", ""),
            ("aaa\n|bbb\nccc", "dd", "aaa\nccc"),
            ("\n|foo\n", "dd", "\n"),
            ("aaa\nbbb\nccc", "dj", "ccc"),
            ("aaa\n|bbb\nccc", "dk", "ccc"),
            ("aaa\nb|bb\nccc", "dG", "aaa"),
            ("aaa\nbbb\n|ccc", "dgg", ""),
            ("foo|(bar)baz", "d%", "foo|baz"),
            ("a\nb", "j2dd", "a\nb"),
            ("", "x", ""),
            ("", "xdw", ""),
            ("ab\n|\ncd", "x", "ab\n\ncd"),
            ("ab\n\ncd", "5x", "\n\ncd"),
            ("ab\n\ncd", "5xX", "\n\ncd"),
        ]);
    }

    #[test]
    fn dot_repeats_the_last_change() {
        check(&[
            ("one two three", "dw.", "|three"),
            ("one two three four", "dw2.", "four"),
            ("abc def ghi", "df ", "def ghi"),
            ("abc def ghi", "df .", "ghi"),
            ("abc", "rxl.", "xxc"),
            ("one\ntwo\nthree", "dd", "two\nthree"),
            ("one\ntwo\nthree", "dd.", "three"),
            ("abCD", "x.", "CD"),
            ("abCD", "x.~", "cD"),
            ("abCD", "x.~.", "cd"),
            ("one two\nthree four", "wD", "one \nthree four"),
            ("one two\nthree four", "wDjw.", "one \nthree "),
            ("abc", "s<Esc>.", "c"),
            ("one\ntwo\nthree", "J.", "one two three"),
            ("Xab", "xp", "aXb"),
            ("Xab", "xp.", "aXXb"),
            ("one |two three", "diw", "one  three"),
            ("one |two three", "diww.", "one  "),
            ("(|one) (two)", "ds)", "one (two)"),
            ("(|one) (two)", "ds)ft.", "one two"),
            ("(|one) (two)", "cs)]", "[one] (two)"),
            ("(|one) (two)", "cs)]ft.", "[one] [two]"),
        ]);
    }

    #[test]
    fn gi_resumes_insert_where_it_last_stopped() {
        check(&[("abc def", "ix<Esc>wgiy<Esc>", "xyabc def")]);
    }

    #[test]
    fn open_line_keeps_indent_and_esc_strips_unused_indent() {
        check(&[
            ("  ab", "o<Esc>", "  ab\n"),
            ("  ab", "Ox<Esc>", "  x\n  ab"),
        ]);
    }

    /// `H`, `M`, `L`, `gj` and `gk` go through the host, which here shows
    /// every line on screen.
    #[test]
    fn screen_motions_take_operators_counts_and_repeat() {
        let text = "one\ntwo\nthree\nfour";
        check(&[
            (text, "jjdH", "four"),
            (text, "dL", ""),
            (text, "jdM", "one\nthree\nfour"),
            ("one two\nthree", "wdgj", "one e"),
            ("a\nb\nc", "dgj.", "c"),
            ("one\ntwo", "d2gj", "one\ntwo"),
        ]);
    }

    #[test]
    fn join_follows_vims_spacing_rules() {
        check(&[
            ("aaa\nbbb\nccc", "J", "aaa bbb\nccc"),
            ("aaa\nbbb\nccc", "3J", "aaa bbb ccc"),
            ("a\n  b\n)c\n\nd", "4J", "a b)c\nd"),
            ("a \nb", "J", "a b"),
            ("\nb", "J", "b"),
            ("a\n  b\nc", "gJ", "a|  b\nc"),
            ("aaa\n \u{301}bbb", "J", "aaa bbb"),
            ("aaa\nbbb\nccc", "VjJ", "aaa bbb\nccc"),
            ("aaa\n  bbb\n  ccc", "VjJ", "aaa bbb\n  ccc"),
        ]);
    }

    #[test]
    fn replace_stays_on_its_line_and_takes_whole_characters() {
        check(&[
            ("hello", "rX", "|Xello"),
            ("hello", "r<CR>", "\nello"),
            ("  ab  cd", "4lr<CR>", "  ab\n  cd"),
            ("hello", "3rx", "xx|xlo"),
            ("a|b\ncd", "3rx", "ab\ncd"),
            ("a|b\ncd", "rx", "ax\ncd"),
            ("e\u{301}z", "rx", "xz"),
            ("👩\u{200d}💻z", "rx", "xz"),
            ("9\u{fe0f}z", "rx", "xz"),
            ("🇨🇦z", "rx", "xz"),
            // Two replacements that join into one flag still replace two.
            ("🇦🇧🇨🇩x", "2r🇺", "|🇺🇺x"),
        ]);
    }

    #[test]
    fn case_operators_take_motions_objects_and_lines() {
        check(&[
            ("hello", "~", "H|ello"),
            ("a|b\ncd", "5~", "aB\ncd"),
            ("e\u{301}x", "~", "E\u{301}|x"),
            ("ßx", "2~", "ẞ|X"),
            ("hello wo|rld", "gUiw", "hello |WORLD"),
            ("hel|lo world", "gU$", "hel|LO WORLD"),
            ("hel|lo world", "gUw", "hel|LO world"),
            ("HELLO WORLD", "guw", "|hello WORLD"),
            ("Hello", "g~l", "|hello"),
            ("a b c", "gU2w", "|A B c"),
            // An empty exclusive span takes the character under the cursor.
            ("one", "gU0", "One"),
            // Doubled operators take lines; only a count keeps the column.
            (
                "one two\nthre|e four\nfive",
                "gUU",
                "one two\n|THREE FOUR\nfive",
            ),
            (
                "one two\nthre|e four\nfive",
                "2g~~",
                "one two\nTHRE|E FOUR\nFIVE",
            ),
            ("one two\nthree four", "gugUgUgU", "ONE TWO\nthree four"),
            ("one t|wo three", "gUiww.", "one TWO THREE"),
            ("one t|wo three", "gUiww.u", "one TWO three"),
            ("one t|wo three", "gUiww.uu", "one |two three"),
            // Each character maps to one character.
            ("ßx", "gUl", "ẞx"),
            ("İx", "gul", "ix"),
        ]);
    }

    #[test]
    fn visual_commands_change_case() {
        check(&[
            ("hello world", "ve~", "HELLO world"),
            ("hello world", "veU", "HELLO world"),
            ("hello world", "vegU", "HELLO world"),
            ("HELLO world", "veu", "hello world"),
            ("ßx", "v~", "ẞx"),
            ("e\u{301}x", "v~", "E\u{301}x"),
            ("İx", "vlu", "|ix"),
        ]);
    }

    #[test]
    fn surround_commands_add_delete_and_change_pairs() {
        check(&[
            ("hello |world", "ysiw\"", "hello \"world\""),
            ("make strings", "ys$\"", "\"make strings\""),
            ("say \"h|ello\" now", "ds\"", "say |hello now"),
            ("say 'h|ello' now", "cs'\"", "say \"hello\" now"),
            ("say `|hello` and 'bye'", "dsq", "say hello and 'bye'"),
            ("x <b>|bold</b> y", "dst", "x bold y"),
            ("x <b>|bold</b> y", "cst\"", "x \"bold\" y"),
            // Delimiters with combining marks go as whole characters.
            ("say \"\u{301}|hello\"\u{301} now", "ds\"", "say hello now"),
            (
                "say '\u{301}|hello'\u{301} now",
                "cs'\"",
                "say \"hello\" now",
            ),
        ]);
    }

    /// Word, bracket and quote objects take counts, search forward on the line and extend Visual selections.
    #[test]
    fn word_and_bracket_objects_take_counts_and_search_forward() {
        check(&[
            ("he|llo world", "diw", " world"),
            ("he|llo\nworld", "diw", "\nworld"),
            ("hello |  world", "diw", "helloworld"),
            ("he|llo world", "daw", "world"),
            ("he|llo\nworld", "daw", "\nworld"),
            ("hello w|orld", "viwd", "hello "),
            ("he|llo\nworld", "viwd", "\nworld"),
            ("aaa b|bb ccc", "viwd", "aaa  ccc"),
            ("foo(b|ar)baz", "di(", "foo()baz"),
            ("foo \"b|ar\" baz", "di\"", "foo \"\" baz"),
            ("say \"h|ello\" now", "diq", "say \"\" now"),
            ("x <b>|bold</b> y", "dit", "x <b></b> y"),
            ("one two three", "daw", "two three"),
            ("one two three", "wdaw", "one three"),
            ("one two three", "wwdaw", "one two"),
            ("one two three", "wdiw", "one  three"),
            ("one two three", "d2aw", "three"),
            ("one two three", "d2iw", "two three"),
            ("one two three", "wviwiwd", "one three"),
            ("one two three", "vawawd", "three"),
            ("foo (bar) baz", "di(", "foo () baz"),
            ("foo (bar) baz", "da(", "foo  baz"),
            ("f(a (b) c) g", "fbd2i(", "f() g"),
            ("f(a (b) c) g", "fbd2a(", "f g"),
            ("f(a (b) c) g", "fbdi(", "f(a () c) g"),
            ("f(a (b) c) g", "fbvi(i(d", "f(a () c) g"),
            ("x \"a b\" y", "di\"", "x \"\" y"),
            ("x \"a b\" y", "da\"", "x y"),
            ("x \"a b\" y", "fad2i\"", "x  y"),
            ("x 'a b' y", "ci'z<Esc>", "x 'z' y"),
        ]);
    }

    /// Quote, sentence and paragraph objects and motions.
    #[test]
    fn quote_sentence_and_paragraph_objects() {
        check(&[
            ("One. Two. Three.", "das", "Two. Three."),
            ("One. Two. Three.", "wwdas", "One. Three."),
            ("One. Two. Three.", "wdis", " Two. Three."),
            ("One. Two. Three.", "d)", "Two. Three."),
            ("One. Two. Three.", "$d(", "One. Two. ."),
            ("One. Two. Three.", "2d)", "Three."),
            ("One. Two. Three.", "))", "One. Two. Three."),
            ("a\n|b\nc\n\nd\n", "dip", "\nd\n"),
            ("a\nb\n\n\nc\n", "dap", "c\n"),
            ("a\nb\n\nc", "dap", "c"),
            ("a\nb\n\nc", "dip", "\nc"),
            ("a\nb\n\nc\nd", "jjjdap", "a\nb"),
            ("a\nb\n\nc\nd", "d}", "\nc\nd"),
            ("a\nb\n\nc\nd", "2d}", ""),
            ("a\nb\n\nc\nd", "3d}", "a\nb\n\nc\nd"),
            ("a\nb\n\n|c\nd\n\ne\n", "vipd", "a\nb\n\n\ne\n"),
            ("a\nb\n\n|c\nd\n\ne\n", "vapd", "a\nb\n\ne\n"),
        ]);
        check_ending_in(
            VimMode::VisualLine,
            &[
                ("a\nb\n\n|c\nd\n\ne\n", "vip", "a\nb\n\nc\n|d\n\ne\n"),
                ("a\nb\n\n|c\nd\n\ne\n", "vap", "a\nb\n\nc\nd\n|\ne\n"),
            ],
        );
    }

    #[test]
    fn code_block_objects_take_the_fenced_lines() {
        let whole = "intro\n```rust\nfn a() {}\nfn b() {}\n```\noutro";
        let inside = "intro\n```rust\nfn a()| {}\nfn b() {}\n```\noutro";
        let on_fence = "intro\n|```rust\nfn a() {}\nfn b() {}\n```\noutro";
        let after = "intro\n```rust\nfn a() {}\nfn b() {}\n```\noutr|o";
        let emptied = "intro\n```rust\n```\noutro";
        check(&[
            (inside, "dic", emptied),
            (inside, "dac", "intro\noutro"),
            (on_fence, "dic", emptied),
            (whole, "dic", emptied),
            (after, "dac", whole),
            // The register holds whole lines.
            (
                inside,
                "yicP",
                "intro\n```rust\nfn a() {}\nfn b() {}\nfn a() {}\nfn b() {}\n```\noutro",
            ),
            // The closing fence must match the opening one.
            (
                "~~~~\n```\nc|ode\n~~~\n~~~~~\nafter",
                "dic",
                "~~~~\n~~~~~\nafter",
            ),
            // An empty block has no inside.
            ("```\n```\nx", "dic", "```\n```\nx"),
        ]);
    }

    /// Word motions on line ends, empty lines and the buffer's last line.
    #[test]
    fn word_motions_stop_where_vim_does() {
        check(&[
            ("a\nb\n\nc\nd", "Gd{", "a\nb\nd"),
            ("one two\nthree", "dw", "two\nthree"),
            ("one two\nthree", "wdw", "one \nthree"),
            ("one two\nthree", "wcwx<Esc>", "one x\nthree"),
            ("one two\nthree", "de", " two\nthree"),
            ("one two\nthree", "wde", "one \nthree"),
            ("one two\nthree", "wwdb", "one \nthree"),
            ("a\n\nb", "dw", "\n\nb"),
            ("a\n\nb", "jdw", "a\nb"),
            ("a b\n", "wdw", "a \n"),
            ("a b\n", "wde", "a "),
            ("a b\n", "3e", "a b\n"),
        ]);
    }

    #[test]
    fn visual_mode_keys_switch_modes_and_move_the_free_end() {
        check_ending_in(
            VimMode::Visual,
            &[
                ("hello", "v", "|hello"),
                ("hello", "vVv", "|hello"),
                ("", "v", ""),
                ("hello world", "vw", "hello |world"),
                ("hello world", "vwo", "|hello world"),
                ("hello worl|d", "vb", "hello |world"),
                ("hello |world", "ve", "hello worl|d"),
                ("aaa\nbbb\n|ccc", "vgg", "|aaa\nbbb\nccc"),
                ("abcabc", "tcv;", "abca|bc"),
            ],
        );
        check_ending_in(
            VimMode::VisualLine,
            &[
                ("aaa\n|bbb\nccc", "V", "aaa\n|bbb\nccc"),
                ("hello", "vV", "|hello"),
            ],
        );
        check(&[("hello", "v<Esc>", "|hello"), ("hello", "vVvv", "|hello")]);
    }

    #[test]
    fn visual_deletes_take_the_selection() {
        check(&[
            ("hello world", "ved", " world"),
            ("hello worl|d", "vbd", "hello "),
            ("aaa\nbbb\nccc", "vjd", "|bb\nccc"),
            ("one two three four", "v2wd", "hree four"),
            ("hello world", "vfwd", "orld"),
            ("aaa\nbbb\n|ccc", "vggd", "cc"),
            ("aaa\n|bbb\nccc", "Vd", "aaa\nccc"),
            ("aaa\nbbb\nccc", "Vjd", "ccc"),
            ("aaa\n|bbb", "Vd", "aaa"),
            ("", "vd", ""),
        ]);
    }

    /// `.` after a Visual command selects the same amount of text from the cursor.
    #[test]
    fn visual_commands_repeat_over_the_same_amount_of_text() {
        check(&[
            ("a b\n", "3ex", "a b\n"),
            ("one two three", "vld.", "two three"),
            ("one two three", "vlld..", "hree"),
            ("one\ntwo\nthree\nfour", "Vd.", "three\nfour"),
            ("one\ntwo\nthree\nfour", "vjd.", "hree\nfour"),
            ("one two\nthree four", "vjd.", "ree four"),
            ("one two three", "vlU.", "ONe two three"),
            ("one two three", "vlr.w.", "....two three"),
            ("one two three", "vlcab<Esc>w.", "abe abo three"),
            ("one\ntwo\nthree", "VjJ", "one two\nthree"),
            ("one\ntwo\nthree", "VjgJ", "onetwo\nthree"),
            ("one\n  two\nthree", "vjJ", "one two\nthree"),
            ("one\ntwo", "vJ", "one two"),
        ]);
    }

    /// Visual `$` and `l` can take the line break, `p` and `J` work on the selection.
    #[test]
    fn visual_commands_reach_the_line_break() {
        check(&[
            ("one\ntwo", "vgJ", "onetwo"),
            ("one two", "v$d", ""),
            ("one\ntwo", "v$d", "two"),
            ("one\ntwo", "vld", "e\ntwo"),
            ("one\ntwo", "v$y$p", "oneone\n\ntwo"),
            ("ab\ncd", "vj$d", ""),
            ("one two", "wv$hd", "one "),
            ("one two three", "ywwvep", "one one  three"),
            ("one two three", "ywwvlp", "one one o three"),
            ("one\ntwo", "yyjvp", "one\n\none\nwo"),
            ("one\ntwo", "yyjVp", "one\none"),
            ("one two", "ywVp", "one "),
            ("one two", "ywwVP", "one "),
            ("one two", "ywvepa<Esc>", "one  two"),
        ]);
    }

    #[test]
    fn yank_leaves_the_cursor_and_text_alone() {
        check(&[
            (
                "hel|lo world\nsecond line",
                "yy",
                "hel|lo world\nsecond line",
            ),
            (
                "he|llo world\nsecond line",
                "Y",
                "he|llo world\nsecond line",
            ),
            // A Visual yank goes back to the start of the selection.
            ("hello |world", "vey", "hello |world"),
        ]);
    }

    #[test]
    fn put_places_text_and_lines() {
        check(&[
            ("hello world", "yw$p", "hello worldhello "),
            ("world", "yw$p", "worldworl|d"),
            ("hello", "yiwP", "hell|ohello"),
            ("ab", "x3p", "baaa"),
            ("one |two\nthree", "Y$p", "one twotwo\nthree"),
            ("hello world", "vey$p", "hello worldhello"),
            ("hello world", "ywwvep", "hello hello "),
            ("aaa\nbbb\nccc", "yyp", "aaa\naaa\nbbb\nccc"),
            ("a\n|\nc", "yyp", "a\n\n\nc"),
            ("aaa\nbbb\nccc", "VyGp", "aaa\nbbb\nccc\naaa"),
            ("a\nb\nc", "ddp", "b\n|a\nc"),
            ("a\nb\n|c", "ddP", "a\nc\nb"),
        ]);
    }

    #[test]
    fn registers_hold_text_apart_from_the_unnamed_one() {
        let lines = "one\ntwo\nthree";
        check(&[
            (lines, "\"ayyjyyj\"ap", "one\ntwo\nthree\none"),
            (lines, "\"ayyjyyj\"app", "one\ntwo\nthree\none\ntwo"),
            // Uppercase names append.
            ("one two", "\"ayiww\"Ayiw$\"ap", "one twoonetwo"),
            ("one\ntwo", "\"ayyj\"Ayy\"ap", "one\ntwo\none\ntwo"),
            // `"0` keeps the last yank through deletes.
            ("keep drop", "yiwwdiw0\"0P", "keepkeep "),
            // The black hole stores nothing, also when `.` repeats it.
            ("keep drop", "yiww\"_diw0P", "keepkeep "),
            ("a b c", "yl\"_x.", "b c"),
            ("a b c", "yl\"_x.$p", "b ca"),
            ("one two", "ve\"cywviw\"cp", "one one"),
        ]);
    }

    #[test]
    fn shift_operators_indent_and_dedent_lines() {
        check(&[
            ("a\nb\nc", ">>", "  |a\nb\nc"),
            ("a\nb\nc", "2>>", "  |a\n  b\nc"),
            ("a\n\nc", ">2j", "  |a\n\n  c"),
            ("    |a\nb", "<<", "  |a\nb"),
            ("\t|a\n b", "<j", "|a\nb"),
            ("a\nb", ">>.", "    |a\nb"),
            ("a\nb\nc", "Vj>", "  |a\n  b\nc"),
            ("a\nb\nc", "Vj2>", "    |a\n    b\nc"),
            ("a |b\nc", "vj<", "|a b\nc"),
            ("x\n|  a\n  b\n\ny", ">ip", "  |x\n    a\n    b\n\ny"),
        ]);
    }

    #[test]
    fn ctrl_a_and_ctrl_x_add_to_the_number_at_or_after_the_cursor() {
        check(&[
            ("x 41 y", "<C-a>", "x 4|2 y"),
            ("x 4|1 y", "<C-x>", "x 4|0 y"),
            ("x 9", "<C-a>", "x 1|0"),
            ("x 0", "<C-x>", "x -|1"),
            ("x -1", "<C-a>", "x |0"),
            ("x -|5", "10<C-a>", "x |5"),
            ("v007", "<C-a>", "v00|8"),
            ("0x0f", "<C-a>", "0x1|0"),
            ("0x|FF", "<C-a>", "0x10|0"),
            ("0x00", "<C-x>", "0xfffffffffffffff|f"),
            ("0b101", "<C-a>", "0b11|0"),
            ("a1 |b2", "<C-a>", "a1 b|3"),
            ("none", "<C-a>", "|none"),
            ("12 af|ter", "<C-a>", "12 af|ter"),
            ("n 1", "5<C-a>.", "n 11"),
            ("n 1", "5<C-a>.uu", "n 1"),
            // Visual adds to the first number of each selected line.
            ("a 1 2\nb 9\nc\nd 3", "Vjjj2<C-a>", "|a 3 2\nb 11\nc\nd 5"),
            ("a 1 2\nb 9\nc\nd 3", "Vjjj2<C-a>u", "a 1 2\nb 9\nc\nd 3"),
            // A charwise selection only takes numbers that start inside it.
            ("1 2 3", "wv<C-x>", "1 1 3"),
        ]);
    }
}
