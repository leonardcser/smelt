use super::parity::Session;
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

fn key(c: char) -> KeyEvent {
    KeyEvent {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::empty(),
        kind: KeyEventKind::Press,
        state: KeyEventState::empty(),
    }
}

fn key_ctrl(c: char) -> KeyEvent {
    KeyEvent {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::empty(),
    }
}

#[test]
fn pending_input_renders_counts_and_substates() {
    let mut state = VimWindowState::default();
    assert_eq!(state.pending_input(), None);

    state.count1 = Some(3);
    assert_eq!(state.pending_input().as_deref(), Some("3"));

    state.sub = SubState::WaitingOp(Op::Delete);
    assert_eq!(state.pending_input().as_deref(), Some("3d"));

    state.count2 = Some(2);
    assert_eq!(state.pending_input().as_deref(), Some("3d2"));

    state.sub = SubState::WaitingOpFind(Op::Delete, FindKind::ForwardTill);
    assert_eq!(state.pending_input().as_deref(), Some("3d2t"));
}

#[test]
fn pending_input_renders_motion_prefixes() {
    let cases = [
        (SubState::WaitingG, "g"),
        (SubState::WaitingZ, "z"),
        (SubState::WaitingBracket(None, false), "["),
        (SubState::WaitingBracket(Some(Op::Yank), true), "y]"),
        (SubState::WaitingMark('`'), "`"),
        (SubState::WaitingR, "r"),
        (SubState::WaitingFind(FindKind::Backward), "F"),
        (SubState::WaitingTextObj(Op::Change, true), "ci"),
        (SubState::WaitingVisualTextObj(false), "a"),
    ];

    for (sub, expected) in cases {
        let state = VimWindowState {
            sub,
            ..Default::default()
        };
        assert_eq!(state.pending_input().as_deref(), Some(expected));
    }
}

struct MemSinkInner {
    text: Option<String>,
    writes: usize,
}
struct MemSink(std::rc::Rc<std::cell::RefCell<MemSinkInner>>);
impl smelt_buffer::clipboard::Sink for MemSink {
    fn read(&mut self) -> Option<String> {
        self.0.borrow().text.clone()
    }
    fn write(&mut self, text: &str) -> Result<(), String> {
        let mut inner = self.0.borrow_mut();
        inner.text = Some(text.to_string());
        inner.writes += 1;
        Ok(())
    }
}
// SAFETY: tests are single-threaded; Rc stays local to the test thread.
unsafe impl Send for MemSink {}

fn mem_sink(initial: Option<&str>) -> std::rc::Rc<std::cell::RefCell<MemSinkInner>> {
    std::rc::Rc::new(std::cell::RefCell::new(MemSinkInner {
        text: initial.map(str::to_string),
        writes: 0,
    }))
}

#[test]
fn document_view_gf_opens_action() {
    let mut mode = VimMode::Normal;
    let mut state = VimWindowState::default();

    assert_eq!(
        handle_viewer_key(key('g'), &mut mode, &mut state),
        DocumentKeyResult::Consumed
    );
    assert_eq!(
        handle_viewer_key(key('f'), &mut mode, &mut state),
        DocumentKeyResult::Command(DocumentCommand::OpenAction)
    );
}

#[test]
fn document_view_visual_text_object_prefix_returns_command() {
    let mut mode = VimMode::Normal;
    let mut state = VimWindowState::default();

    assert_eq!(
        handle_viewer_key(key('v'), &mut mode, &mut state),
        DocumentKeyResult::Command(DocumentCommand::StartVisual)
    );
    assert_eq!(mode, VimMode::Visual);
    assert_eq!(
        handle_viewer_key(key('i'), &mut mode, &mut state),
        DocumentKeyResult::Consumed
    );
    assert_eq!(state.pending_input().as_deref(), Some("i"));
    assert_eq!(
        handle_viewer_key(key('p'), &mut mode, &mut state),
        DocumentKeyResult::Command(DocumentCommand::TextObject(
            DocumentTextObject::new(true, 'p').unwrap()
        ))
    );
}

fn viewer_keys(keys: &str) -> (DocumentKeyResult, VimWindowState) {
    let mut mode = VimMode::Normal;
    let mut state = VimWindowState::default();
    let mut result = DocumentKeyResult::Consumed;
    for c in keys.chars() {
        result = handle_viewer_key(key(c), &mut mode, &mut state);
    }
    (result, state)
}

fn block_move(kind: char, forward: bool, count: Option<usize>) -> DocumentCommand {
    DocumentCommand::Move {
        motion: Motion::Block(BlockMotion { kind, forward }),
        count,
    }
}

#[test]
fn document_view_z_commands_scroll_the_cursor_row() {
    for (keys, at) in [
        ("zt", ScrollTo::Top),
        ("zz", ScrollTo::Center),
        ("zb", ScrollTo::Bottom),
    ] {
        assert_eq!(
            viewer_keys(keys).0,
            DocumentKeyResult::Command(DocumentCommand::ScrollCursor(at)),
            "{keys}"
        );
    }
}

#[test]
fn document_view_brackets_wait_for_a_block_kind() {
    let (result, state) = viewer_keys("]");
    assert_eq!(result, DocumentKeyResult::Consumed);
    assert_eq!(state.pending_input().as_deref(), Some("]"));

    assert_eq!(
        viewer_keys("[u").0,
        DocumentKeyResult::Command(block_move('u', false, None))
    );
    assert_eq!(
        viewer_keys("]]").0,
        DocumentKeyResult::Command(block_move(']', true, None))
    );
}

#[test]
fn document_view_block_motions_take_counts() {
    assert_eq!(
        viewer_keys("3]u").0,
        DocumentKeyResult::Command(block_move('u', true, Some(3)))
    );
    let (result, state) = viewer_keys("2[t");
    assert_eq!(
        result,
        DocumentKeyResult::Command(block_move('t', false, Some(2)))
    );
    assert!(state.is_idle());
}

fn ctrl_key(c: char, state: &mut VimWindowState) -> DocumentKeyResult {
    let mut mode = VimMode::Normal;
    handle_viewer_key(
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
        &mut mode,
        state,
    )
}

fn jump(jump: JumpMove) -> DocumentKeyResult {
    DocumentKeyResult::Command(DocumentCommand::Jump(jump))
}

#[test]
fn document_view_jump_list_keys() {
    let mut state = VimWindowState::default();
    assert_eq!(ctrl_key('o', &mut state), jump(JumpMove::Older(1)));
    assert_eq!(ctrl_key('i', &mut state), jump(JumpMove::Newer(1)));

    let (result, mut state) = viewer_keys("3");
    assert_eq!(result, DocumentKeyResult::Consumed);
    assert_eq!(ctrl_key('o', &mut state), jump(JumpMove::Older(3)));
    assert!(state.is_idle());

    let mut mode = VimMode::Normal;
    let mut state = VimWindowState::default();
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(
        handle_viewer_key(tab, &mut mode, &mut state),
        jump(JumpMove::Newer(1))
    );
}

#[test]
fn document_view_quote_marks_jump_to_marks_and_the_previous_position() {
    let (result, state) = viewer_keys("'");
    assert_eq!(result, DocumentKeyResult::Consumed);
    assert_eq!(state.pending_input().as_deref(), Some("'"));
    assert_eq!(viewer_keys("''").0, jump(JumpMove::Previous));
    assert_eq!(viewer_keys("``").0, jump(JumpMove::Previous));

    assert_eq!(viewer_keys("'a").0, jump(JumpMove::Mark('a')));
    assert_eq!(
        viewer_keys("ma").0,
        DocumentKeyResult::Command(DocumentCommand::SetMark('a'))
    );
    let (result, state) = viewer_keys("'A");
    assert_eq!(result, DocumentKeyResult::Consumed);
    assert!(state.is_idle());
}

#[test]
fn document_view_yank_takes_a_block_motion() {
    let (result, state) = viewer_keys("y]");
    assert_eq!(result, DocumentKeyResult::Consumed);
    assert_eq!(state.pending_input().as_deref(), Some("y]"));
    assert_eq!(
        viewer_keys("y]u").0,
        DocumentKeyResult::Command(DocumentCommand::YankMotion {
            motion: Motion::Block(BlockMotion {
                kind: 'u',
                forward: true,
            }),
            count: None,
        })
    );
    assert_eq!(
        viewer_keys("2y[[").0,
        DocumentKeyResult::Command(DocumentCommand::YankMotion {
            motion: Motion::Block(BlockMotion {
                kind: '[',
                forward: false,
            }),
            count: Some(2),
        })
    );
}

#[test]
fn document_view_block_prefix_is_cancelled_by_a_non_character_key() {
    let mut mode = VimMode::Normal;
    let mut state = VimWindowState::default();
    handle_viewer_key(key(']'), &mut mode, &mut state);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        handle_viewer_key(esc, &mut mode, &mut state),
        DocumentKeyResult::Consumed
    );
    assert!(state.is_idle());
}

#[test]
fn control_keys_vim_does_not_own_pass_through() {
    for (mode_key, control) in [('i', 'w'), ('v', 'c')] {
        let mut h = Session::new("hello");
        h.press(key(mode_key));
        assert_eq!(
            h.press(key_ctrl(control)),
            Action::Passthrough,
            "{mode_key} then ctrl-{control}"
        );
    }
}

#[test]
fn paste_cursor_stays_on_a_grapheme_boundary_after_resegmentation() {
    for (text, register, put, expected) in
        [("a", "\u{301}", 'p', "a\u{301}"), ("🇨🇦", "🇧", 'P', "🇧🇨🇦")]
    {
        let mut h = Session::new(text);
        h.clipboard
            .kill_ring
            .set_with_linewise(AttachedText::plain(register), false);
        h.press(key(put));
        assert_eq!(h.buf, expected, "{put}");
        assert_eq!(h.cpos, 0, "{put}");
    }
}

/// `a`, an image and `b`, with the cursor on the image.
fn session_with_image() -> (Session, smelt_buffer::attachment::Attachment) {
    use smelt_buffer::attachment::{Attachment, ATTACHMENT_MARKER};
    let image = Attachment::image("cat.png".into(), "data:cat".into());
    let mut h = Session::new(&format!("a{ATTACHMENT_MARKER}b"));
    h.attachments.push(image.clone());
    h.cpos = 1;
    (h, image)
}

#[test]
fn cut_attachment_pastes_back_as_the_same_attachment() {
    use smelt_buffer::attachment::ATTACHMENT_MARKER;
    let (mut h, image) = session_with_image();
    h.keys("x");
    assert_eq!(h.buf, "ab");
    assert!(h.attachments.is_empty());
    h.keys("p");
    assert_eq!(h.buf, format!("ab{ATTACHMENT_MARKER}"));
    assert_eq!(h.attachments, vec![image.clone()]);
    assert_eq!(h.cpos, 2, "cursor sits on the pasted attachment");
    h.keys("P");
    assert_eq!(h.attachments, vec![image.clone(), image]);
}

#[test]
fn yanked_attachment_fills_every_count_and_register() {
    use smelt_buffer::attachment::ATTACHMENT_MARKER;
    let (mut h, image) = session_with_image();
    h.keys("\"qyl02\"qP");
    assert_eq!(
        h.buf,
        format!("{ATTACHMENT_MARKER}{ATTACHMENT_MARKER}a{ATTACHMENT_MARKER}b")
    );
    assert_eq!(h.attachments, vec![image.clone(), image.clone(), image]);
}

#[test]
fn undoing_a_paste_drops_only_the_pasted_attachment() {
    let (mut h, image) = session_with_image();
    h.keys("ylp");
    assert_eq!(h.attachments.len(), 2);
    h.keys("u");
    assert_eq!(h.attachments, vec![image]);
}

#[test]
fn yank_stages_in_kill_ring_with_source_range() {
    // Vim deliberately does NOT push to the system clipboard - the host
    // observes `kill_ring.yank_tick()` and pushes the rendered form via
    // `Buffer::sync_clipboard_from_kill_ring`, so the prompt/transcript
    // copier can transform attachment markers / fold markers before paste.
    let inner = mem_sink(None);
    let clipboard = Clipboard::new(Box::new(MemSink(inner.clone())));
    let mut h = Session::with_clipboard("hello world", clipboard);
    let tick_before = h.clipboard.kill_ring.yank_tick();
    h.keys("yw");
    assert_eq!(h.clipboard.kill_ring.current().text(), "hello ");
    assert_eq!(h.clipboard.kill_ring.source_range(), Some((0, 6)));
    assert!(h.clipboard.kill_ring.yank_tick() > tick_before);
    // System clipboard was not touched by vim.
    let s = inner.borrow();
    assert_eq!(s.writes, 0);
}

#[test]
fn paste_prefers_external_clipboard_when_updated() {
    // External tool put "pasted" on the clipboard. `p` should use
    // that instead of whatever is in the kill ring.
    let inner = mem_sink(Some("pasted"));
    let clipboard = Clipboard::new(Box::new(MemSink(inner)));
    let mut h = Session::with_clipboard("abc", clipboard);
    h.clipboard
        .kill_ring
        .set_with_linewise(AttachedText::plain("stale"), false);
    h.keys("$p");
    assert_eq!(h.buf, "abcpasted");
}

#[test]
fn paste_keeps_kill_ring_when_clipboard_matches_last_write() {
    // Kill ring was the last writer - its linewise flag matters
    // for `p` placement, so we must not overwrite charwise.
    let inner = mem_sink(Some("line\n"));
    let clipboard = Clipboard::new(Box::new(MemSink(inner)));
    let mut h = Session::with_clipboard("abc\n", clipboard);
    // Simulate a prior `yy`: linewise + clipboard mirror.
    h.clipboard
        .kill_ring
        .set_with_linewise(AttachedText::plain("line\n"), true);
    h.clipboard
        .kill_ring
        .record_clipboard_write("line\n".to_string());
    // Position on first line, then `p` - linewise pastes below.
    h.keys("p");
    assert!(h.buf.contains("line\n"));
    assert!(h.clipboard.kill_ring.is_linewise());
}

#[test]
fn test_undo_clamps_visual_anchor_when_source_shrinks() {
    let mut h = Session::new("");
    // Type into the empty buffer, then set the anchor past byte 0.
    h.keys("iab<Esc>");
    h.cpos = 2;
    h.vim_state.visual_anchor = 2;
    // `u` restores empty source - the stale anchor must follow.
    h.keys("u");
    assert_eq!(h.buf, "");
    assert!(
        h.vim_state.visual_anchor <= h.buf.len(),
        "undo left stale visual_anchor {} past source len {}",
        h.vim_state.visual_anchor,
        h.buf.len(),
    );
}

#[test]
fn named_yanks_leave_the_system_clipboard_alone() {
    let mut h = Session::new("one two");
    let tick = h.clipboard.kill_ring.yank_tick();
    h.keys("\"byw");
    assert_eq!(h.clipboard.kill_ring.yank_tick(), tick);
    assert_eq!(
        h.clipboard
            .kill_ring
            .register('b')
            .map(|(text, linewise)| (text.text(), linewise)),
        Some(("one ", false))
    );
    h.keys("yw");
    assert!(h.clipboard.kill_ring.yank_tick() > tick);
}

#[test]
fn register_is_forgotten_after_its_command() {
    let mut h = Session::new("one two");
    h.keys("\"ayiw");
    assert!(h.vim_state.is_idle());
    assert_eq!(h.vim_state.pending_input(), None);
    h.keys("\"a2");
    assert_eq!(h.vim_state.pending_input().as_deref(), Some("\"a2"));
    h.keys("<Esc>");
    assert!(h.vim_state.is_idle());
}

#[test]
fn dot_register_puts_the_last_insert() {
    let mut h = Session::new("x");
    h.clipboard.kill_ring.set_last_insert(Some("hi".into()));
    h.keys("\".p");
    assert_eq!(h.buf, "xhi");
}

#[test]
fn code_block_objects_take_the_next_block_after_the_cursor() {
    let text = "```\none\n```\nprose\n~~~\ntwo\n~~~\nend";
    let mut h = Session::new(text);
    h.cpos = text.find("prose").unwrap();
    h.keys("yic");
    assert_eq!(h.clipboard.kill_ring.current().text(), "two");
    assert_eq!(h.cpos, text.find("two").unwrap(), "the cursor moves to it");
    h.keys("ggyac");
    assert_eq!(h.clipboard.kill_ring.current().text(), "```\none\n```");
    h.cpos = text.find("end").unwrap();
    h.keys("dac");
    assert_eq!(h.buf, text, "no block after the last one");
}
