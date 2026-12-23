//! Native keymap scopes: the scopes whose actions Rust implements. Windows
//! carry them as base scopes (`smelt_edit::Ui::set_base_scope`), and
//! `runtime/lua/smelt/keymaps.lua` declares their actions and
//! default keys, so users rebind them like any other scope.

/// Text motion and editing actions of the prompt and of text viewers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextAction {
    // Submit
    Submit,
    SubmitToRequestQueue,
    InsertNewline,
    IndentedNewline,
    InsertTab,

    // Navigation
    MoveLeft,
    MoveRight,
    MoveWordForward,
    MoveWordBackward,
    MoveStartOfLine,
    MoveEndOfLine,
    MoveUp,
    MoveDown,
    MoveStartOfBuffer,
    MoveEndOfBuffer,
    HistoryPrev,
    HistoryNext,

    // Editing
    Backspace,
    DeleteCharForward,
    DeleteWordBackward,
    DeleteWordForward,
    DeleteToStartOfLine,
    DeleteToEndOfLine,
    KillToEndOfLine,
    KillToStartOfLine,
    Yank,
    YankPop,
    UppercaseWord,
    LowercaseWord,
    CapitalizeWord,
    Undo,
    Redo,

    // Page motion
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    ScrollLineUp,
    ScrollLineDown,

    // Clipboard
    Paste,
    CopySelection,
    CutSelection,

    // Selection
    SelectLeft,
    SelectRight,
    SelectUp,
    SelectDown,
    SelectWordForward,
    SelectWordBackward,
    SelectStartOfLine,
    SelectEndOfLine,
    SelectAll,
}

/// Actions of text viewers (scope `viewer`): motion, selection and copy.
const VIEWER_ACTIONS: &[(&str, TextAction)] = &[
    ("move_left", TextAction::MoveLeft),
    ("move_right", TextAction::MoveRight),
    ("move_up", TextAction::MoveUp),
    ("move_down", TextAction::MoveDown),
    ("word_forward", TextAction::MoveWordForward),
    ("word_backward", TextAction::MoveWordBackward),
    ("line_start", TextAction::MoveStartOfLine),
    ("line_end", TextAction::MoveEndOfLine),
    ("buffer_start", TextAction::MoveStartOfBuffer),
    ("buffer_end", TextAction::MoveEndOfBuffer),
    ("page_up", TextAction::PageUp),
    ("page_down", TextAction::PageDown),
    ("half_page_up", TextAction::HalfPageUp),
    ("half_page_down", TextAction::HalfPageDown),
    ("scroll_line_up", TextAction::ScrollLineUp),
    ("scroll_line_down", TextAction::ScrollLineDown),
    ("select_left", TextAction::SelectLeft),
    ("select_right", TextAction::SelectRight),
    ("select_up", TextAction::SelectUp),
    ("select_down", TextAction::SelectDown),
    ("select_word_forward", TextAction::SelectWordForward),
    ("select_word_backward", TextAction::SelectWordBackward),
    ("select_line_start", TextAction::SelectStartOfLine),
    ("select_line_end", TextAction::SelectEndOfLine),
    ("copy", TextAction::CopySelection),
];

/// Editing, shared by plugin editor windows and the prompt.
const EDIT_ACTIONS: &[(&str, TextAction)] = &[
    ("newline", TextAction::InsertNewline),
    ("indented_newline", TextAction::IndentedNewline),
    ("insert_tab", TextAction::InsertTab),
    ("backspace", TextAction::Backspace),
    ("delete_char", TextAction::DeleteCharForward),
    ("delete_word_backward", TextAction::DeleteWordBackward),
    ("delete_word_forward", TextAction::DeleteWordForward),
    ("delete_to_line_start", TextAction::DeleteToStartOfLine),
    ("kill_line_end", TextAction::KillToEndOfLine),
    ("kill_line_start", TextAction::KillToStartOfLine),
    ("yank", TextAction::Yank),
    ("yank_pop", TextAction::YankPop),
    ("upcase_word", TextAction::UppercaseWord),
    ("downcase_word", TextAction::LowercaseWord),
    ("capitalize_word", TextAction::CapitalizeWord),
    ("undo", TextAction::Undo),
    ("redo", TextAction::Redo),
    ("paste", TextAction::Paste),
    ("cut", TextAction::CutSelection),
];

const PROMPT_ACTIONS: &[(&str, TextAction)] = &[
    ("submit", TextAction::Submit),
    ("steer", TextAction::SubmitToRequestQueue),
    ("history_prev", TextAction::HistoryPrev),
    ("history_next", TextAction::HistoryNext),
    ("paste_image", TextAction::Paste),
];

/// Editing of single-line text inputs (scope `input`). Deleting to an end of
/// the line leaves the clipboard alone, unlike in the prompt.
const INPUT_ACTIONS: &[(&str, TextAction)] = &[
    ("backspace", TextAction::Backspace),
    ("delete_char", TextAction::DeleteCharForward),
    ("delete_word_backward", TextAction::DeleteWordBackward),
    ("delete_word_forward", TextAction::DeleteWordForward),
    ("kill_line_start", TextAction::DeleteToStartOfLine),
    ("kill_line_end", TextAction::DeleteToEndOfLine),
    ("move_left", TextAction::MoveLeft),
    ("move_right", TextAction::MoveRight),
    ("word_backward", TextAction::MoveWordBackward),
    ("word_forward", TextAction::MoveWordForward),
    ("line_start", TextAction::MoveStartOfLine),
    ("line_end", TextAction::MoveEndOfLine),
    ("select_left", TextAction::SelectLeft),
    ("select_right", TextAction::SelectRight),
    ("select_word_backward", TextAction::SelectWordBackward),
    ("select_word_forward", TextAction::SelectWordForward),
    ("select_line_start", TextAction::SelectStartOfLine),
    ("select_line_end", TextAction::SelectEndOfLine),
    ("select_all", TextAction::SelectAll),
    ("undo", TextAction::Undo),
    ("redo", TextAction::Redo),
];

/// Transcript fold changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fold {
    Toggle,
    Open,
    Close,
    OpenAll,
    CloseAll,
}

/// An action of a native scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NativeAction {
    /// A text action of the prompt.
    Prompt(TextAction),
    /// A text action of a plugin editor window.
    Editor(TextAction),
    /// A text action of a viewer.
    View(TextAction),
    /// Prompt: clear the prompt, else cancel the turn, else quit.
    Interrupt,
    /// Prompt: edit the prompt in `$EDITOR`.
    EditInEditor,
    /// Transcript: give focus back to the prompt.
    LeaveTranscript,
    /// Transcript: fold or unfold blocks.
    Fold(Fold),
    /// A text action of a single-line input.
    Input(TextAction),
    InputSubmit,
    /// Program: stop typing into it and browse its output.
    BrowseProgram,
    /// Program: type into it again.
    ResumeProgram,
}

fn text(table: &[(&str, TextAction)], action: &str) -> Option<TextAction> {
    table
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, action)| *action)
}

/// The native implementation of `action` in scope `scope`.
pub(crate) fn native_action(scope: &str, action: &str) -> Option<NativeAction> {
    match scope {
        "prompt" => match action {
            "interrupt" => Some(NativeAction::Interrupt),
            "edit_in_editor" => Some(NativeAction::EditInEditor),
            _ => text(PROMPT_ACTIONS, action)
                .or_else(|| text(EDIT_ACTIONS, action))
                .or_else(|| text(VIEWER_ACTIONS, action))
                .map(NativeAction::Prompt),
        },
        "editor" => text(EDIT_ACTIONS, action)
            .or_else(|| text(VIEWER_ACTIONS, action))
            .map(NativeAction::Editor),
        "viewer" => text(VIEWER_ACTIONS, action).map(NativeAction::View),
        "transcript" => match action {
            "leave" => Some(NativeAction::LeaveTranscript),
            "fold_toggle" => Some(NativeAction::Fold(Fold::Toggle)),
            "fold_open" => Some(NativeAction::Fold(Fold::Open)),
            "fold_close" => Some(NativeAction::Fold(Fold::Close)),
            "unfold_all" => Some(NativeAction::Fold(Fold::OpenAll)),
            "fold_all" => Some(NativeAction::Fold(Fold::CloseAll)),
            _ => text(VIEWER_ACTIONS, action).map(NativeAction::View),
        },
        "input" => match action {
            "submit" => Some(NativeAction::InputSubmit),
            _ => text(INPUT_ACTIONS, action).map(NativeAction::Input),
        },
        "program" => match action {
            "browse" => Some(NativeAction::BrowseProgram),
            "resume" => Some(NativeAction::ResumeProgram),
            _ => text(VIEWER_ACTIONS, action).map(NativeAction::View),
        },
        _ => None,
    }
}
