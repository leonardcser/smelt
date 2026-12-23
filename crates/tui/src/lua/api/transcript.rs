//! `smelt.transcript` bindings for committed view observation, semantic
//! navigation, and rendered transcript inspection.

use crate::app::transcript::TranscriptNavigationDirection;
use crate::app::transcript_detail::TranscriptDetailKind;
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, Tier};
use smelt_core::lua::lua_type::{LuaCallback, LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::reg::LuaReg;
use smelt_transcript::content::stream_parser::StreamParser;
use smelt_transcript::content::transcript::Transcript;

use super::buf::LuaBuf;
use super::win::LuaWin;

#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.transcript.Role")]
pub enum LuaTranscriptRole {
    User,
    Mode,
    Delivery,
    Assistant,
    Thinking,
    Tool,
    Code,
    Exec,
    Compacted,
    #[lua(rename = "compaction_preview")]
    CompactionPreview,
}

impl LuaTranscriptRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Mode => "mode",
            Self::Delivery => "delivery",
            Self::Assistant => "assistant",
            Self::Thinking => "thinking",
            Self::Tool => "tool",
            Self::Code => "code",
            Self::Exec => "exec",
            Self::Compacted => "compacted",
            Self::CompactionPreview => "compaction_preview",
        }
    }
}

/// Filters accepted by semantic previous/next block navigation.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.transcript.NavigationOpts")]
pub struct LuaTranscriptNavigationOpts {
    /// Match only blocks with this semantic role. Defaults to `user`.
    pub role: Option<LuaTranscriptRole>,
}

#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.transcript.RevealAlign")]
pub enum LuaTranscriptRevealAlign {
    Top,
}

/// Viewport placement used when revealing a semantic transcript target.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.transcript.RevealOpts")]
pub struct LuaTranscriptRevealOpts {
    /// Target alignment within the transcript viewport. Currently only `top`.
    pub align: Option<LuaTranscriptRevealAlign>,
    /// Rows to reserve above the target. Defaults to the transcript's `top_inset`.
    pub top_padding: Option<crate::smelt_edit::RowIndex>,
    /// Move the transcript cursor to the start of the target's text. Defaults to true.
    pub move_cursor: Option<bool>,
}

pub(crate) fn block_snapshot_table(
    lua: &Lua,
    snap: crate::app::transcript::TranscriptBlockSnapshot,
) -> LuaResult<mlua::Table> {
    let t = lua.create_table()?;
    t.set("record_index", snap.record_index)?;
    t.set("block_id", snap.block_id.get())?;
    t.set("role", snap.role)?;
    t.set("first_row", snap.first_row)?;
    t.set("rows", snap.rows)?;
    t.set("first_line", snap.first_line)?;
    t.set("streaming", snap.streaming)?;
    Ok(t)
}

#[derive(Clone, Debug)]
pub(crate) struct LuaTranscriptTarget {
    session_id: String,
    record_index: usize,
    block_id: smelt_transcript::transcript_model::BlockId,
    role: &'static str,
    first_line: String,
}

impl LuaTranscriptTarget {
    fn from_block(
        session_id: String,
        block: crate::app::transcript::TranscriptNavigationBlock,
    ) -> Self {
        Self {
            session_id,
            record_index: block.record_index,
            block_id: block.block_id,
            role: block.role,
            first_line: block.first_line,
        }
    }
}

impl LuaType for LuaTranscriptTarget {
    fn lua_type() -> String {
        "smelt.transcript.Target".into()
    }
}

impl mlua::FromLua for LuaTranscriptTarget {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let target = mlua::AnyUserData::from_lua(value, lua)?;
        let target = target.borrow::<Self>()?.clone();
        Ok(target)
    }
}

impl mlua::UserData for LuaTranscriptTarget {
    fn add_fields<F: mlua::UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("block_id", |_, this| Ok(this.block_id.get()));
        fields.add_field_method_get("role", |_, this| Ok(this.role));
        fields.add_field_method_get("first_line", |_, this| Ok(this.first_line.clone()));
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LuaTranscriptView {
    view: crate::app::CommittedTranscriptView,
}

impl LuaTranscriptView {
    pub(crate) fn new(view: crate::app::CommittedTranscriptView) -> Self {
        Self { view }
    }

    fn navigation_target(
        &self,
        role: Option<LuaTranscriptRole>,
        previous: bool,
    ) -> Option<LuaTranscriptTarget> {
        let anchor = self.view.state.anchor?;
        let session_id = self.view.state.session_id.clone();
        let role = role.unwrap_or(LuaTranscriptRole::User).as_str();
        let direction = TranscriptNavigationDirection::from_forward(!previous);
        crate::lua::try_with_app(|app| {
            let transcript = app.conversation.transcript();
            if app.conversation.session().id != session_id
                || transcript.history().navigation_generation()
                    != self.view.state.navigation_generation
            {
                return None;
            }
            transcript
                .navigation_block(anchor, &[role], direction)
                .map(|block| LuaTranscriptTarget::from_block(session_id, block))
        })
        .flatten()
    }
}

impl LuaType for LuaTranscriptView {
    fn lua_type() -> String {
        "smelt.transcript.View".into()
    }
}

impl mlua::UserData for LuaTranscriptView {
    fn add_fields<F: mlua::UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("revision", |_, this| Ok(this.view.revision));
        fields.add_field_method_get("window", |_, _| {
            Ok(LuaWin {
                id: crate::app::TRANSCRIPT_WIN,
            })
        });
        fields.add_field_method_get("viewport", |lua, this| {
            let viewport = lua.create_table()?;
            viewport.set("width", this.view.state.width)?;
            viewport.set("height", this.view.state.height)?;
            viewport.set("content_width", this.view.state.content_width)?;
            viewport.set("scrollable", this.view.state.scrollable)?;
            viewport.set("following_tail", this.view.state.following_tail)?;
            viewport.set("at_top", this.view.state.at_top)?;
            viewport.set("at_bottom", this.view.state.at_bottom)?;
            Ok(viewport)
        });
        fields.add_field_method_get("focused", |_, this| Ok(this.view.state.focused));
        fields.add_field_method_get("cursor", |lua, this| {
            let Some(viewport_row) = this.view.state.cursor_viewport_row else {
                return Ok(mlua::Value::Nil);
            };
            let cursor = lua.create_table()?;
            cursor.set("viewport_row", viewport_row)?;
            Ok(mlua::Value::Table(cursor))
        });
    }

    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method(
            "previous_block",
            |_, this, opts: Option<LuaTranscriptNavigationOpts>| {
                Ok(this.navigation_target(opts.and_then(|opts| opts.role), true))
            },
        );
        methods.add_method(
            "next_block",
            |_, this, opts: Option<LuaTranscriptNavigationOpts>| {
                Ok(this.navigation_target(opts.and_then(|opts| opts.role), false))
            },
        );
    }
}

/// Options for `smelt.transcript.move_block`.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.transcript.MoveBlockOpts")]
pub struct LuaTranscriptMoveBlockOpts {
    /// Move to a following block instead of a preceding one. Defaults to false.
    pub forward: Option<bool>,
    /// How many blocks to move. Defaults to 1.
    pub count: Option<crate::smelt_edit::RowIndex>,
}

/// Rendering options for `smelt.transcript.stream`.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.transcript.StreamOpts")]
pub struct LuaTranscriptStreamOpts {
    /// Rendering width in terminal cells. Defaults to the target window's
    /// content width when the buffer is visible, then falls back to the current
    /// terminal width minus dialog gutters.
    pub width: Option<u16>,
}

/// Transcript-shaped renderer for plugin-owned buffers. It feeds text deltas
/// through the same `StreamParser` + `TranscriptProjection` pipeline as the
/// main transcript, so streaming markdown, fenced code, tables, highlights,
/// and block finalization behave identically outside the transcript pane.
pub struct LuaTranscriptStream {
    state: std::rc::Rc<std::cell::RefCell<TranscriptStreamState>>,
}

pub(crate) type WeakTranscriptStream = std::rc::Weak<std::cell::RefCell<TranscriptStreamState>>;

pub(crate) struct TranscriptStreamState {
    buf: LuaBuf,
    transcript: Transcript,
    parser: StreamParser,
    projection: smelt_view::transcript_buf::TranscriptProjection,
    width: Option<u16>,
    /// Records before the answer being streamed.
    answer_start: usize,
    raw_text: String,
    /// Paces the newest glyphs of the buffer, which is one segment.
    reveal: crate::app::stream_reveal::StreamReveal<()>,
}

impl LuaTranscriptStream {
    fn new(buf: LuaBuf, opts: Option<LuaTranscriptStreamOpts>) -> LuaResult<Self> {
        let state = std::rc::Rc::new(std::cell::RefCell::new(TranscriptStreamState {
            buf,
            transcript: Transcript::new(),
            parser: StreamParser::new(),
            projection: smelt_view::transcript_buf::TranscriptProjection::new(),
            width: opts.and_then(|opts| opts.width),
            answer_start: 0,
            raw_text: String::new(),
            reveal: Default::default(),
        }));
        crate::lua::with_app(|app| {
            app.plugin_streams.push(std::rc::Rc::downgrade(&state));
        })?;
        Ok(Self { state })
    }

    fn update(
        &self,
        edit: impl FnOnce(&mut TranscriptStreamState, &crate::app::TuiApp),
    ) -> LuaResult<()> {
        crate::lua::with_app(|app| {
            let state = &mut *self.state.borrow_mut();
            edit(state, app);
            state.render(app);
        })
    }
}

impl TranscriptStreamState {
    /// Project the stream into its buffer, at its own width or that of the
    /// widest window showing it.
    fn render(&mut self, app: &mut crate::app::TuiApp) {
        let buffer_id = self.buf.id;
        let width = self
            .width
            .or_else(|| {
                app.ui
                    .iter_wins()
                    .filter(|(_, window)| window.buf == buffer_id)
                    .filter_map(|(window, _)| app.ui.win_content_width(window))
                    .max()
            })
            .unwrap_or_else(|| smelt_view::term_width().saturating_sub(2).max(1) as u16)
            .max(1);
        let theme = app.ui.theme().clone();
        let Some(buffer) = app.ui.buf_mut(buffer_id) else {
            return;
        };
        self.projection.project_all(
            &app.lua,
            buffer,
            &mut self.transcript.history,
            width,
            &theme,
        );
    }

    pub(crate) fn buf(&self) -> crate::smelt_edit::BufId {
        self.buf.id
    }

    pub(crate) fn reveal_mut(&mut self) -> &mut crate::app::stream_reveal::StreamReveal<()> {
        &mut self.reveal
    }

    fn reset(&mut self) {
        self.answer_start = 0;
        self.discard();
    }

    /// Drop the answer being streamed and keep the blocks before it.
    fn discard(&mut self) {
        self.reveal.finish_all();
        self.parser.clear();
        self.transcript.truncate_records(self.answer_start);
        self.raw_text.clear();
    }

    /// End the current answer and append a user message. The next answer
    /// streams below it.
    fn push_user(&mut self, text: String) {
        self.reveal.finish_all();
        self.parser
            .flush_streaming_text(&mut self.transcript.history);
        self.raw_text.clear();
        self.transcript.push(smelt_core::Block::User {
            text,
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        self.answer_start = self.transcript.history.record_count();
        self.track();
    }

    /// Type out what arrives from here on. Blocks already shown stay.
    fn track(&mut self) {
        let baseline = if self.raw_text.is_empty() && self.answer_start == 0 {
            crate::app::stream_reveal::Baseline::Empty
        } else {
            crate::app::stream_reveal::Baseline::Current
        };
        self.reveal.track((), 0, baseline);
    }
}

impl LuaType for LuaTranscriptStream {
    fn lua_type() -> String {
        "smelt.transcript.Stream".into()
    }
}

impl mlua::UserData for LuaTranscriptStream {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("append", |_, this, delta: String| {
            if delta.is_empty() {
                return Ok(());
            }
            this.update(|state, app| {
                if !state.reveal.tracks(&()) {
                    state.track();
                }
                state.reveal.arrive(
                    &(),
                    app.stream_event_arrived_at
                        .unwrap_or_else(|| app.core.clock.instant_now()),
                );
                state.raw_text.push_str(&delta);
                state
                    .parser
                    .append_streaming_text(&mut state.transcript.history, &delta);
            })
        });
        methods.add_method_mut("finish", |_, this, final_text: Option<String>| {
            this.update(|state, _| {
                if let Some(text) =
                    final_text.filter(|text| !text.is_empty() && *text != state.raw_text)
                {
                    state.discard();
                    state
                        .parser
                        .append_streaming_text(&mut state.transcript.history, &text);
                    state.raw_text = text;
                } else {
                    state.reveal.finish_all();
                }
                state
                    .parser
                    .flush_streaming_text(&mut state.transcript.history);
            })
        });
        methods.add_method_mut("user", |_, this, text: String| {
            this.update(|state, _| state.push_user(text))
        });
        methods.add_method_mut("discard", |_, this, ()| {
            this.update(|state, _| {
                state.discard();
                state.track();
            })
        });
        methods.add_method_mut("reset", |_, this, ()| this.update(|state, _| state.reset()));
        methods.add_method_mut("width", |_, this, width: Option<u16>| {
            if let Some(width) = width {
                this.update(|state, _| state.width = Some(width.max(1)))?;
            }
            Ok(this.state.borrow().width)
        });
    }
}

fn fold_action(action: &str) -> LuaResult<smelt_view::transcript_buf::FoldAction> {
    use smelt_view::transcript_buf::FoldAction;
    match action {
        "toggle" => Ok(FoldAction::Toggle),
        "peek" => Ok(FoldAction::Peek),
        "open" => Ok(FoldAction::Open),
        "close" => Ok(FoldAction::Close),
        other => Err(mlua::Error::external(format!(
            "smelt.transcript.fold: unknown action `{other}`; expected toggle, peek, open or close"
        ))),
    }
}

/// What `smelt.transcript.fold` applies its action to.
enum FoldTarget {
    All,
    Row {
        row: crate::smelt_edit::RowIndex,
        explicit: bool,
    },
    Kind(String),
}

impl FoldTarget {
    fn from_lua(value: mlua::Value) -> LuaResult<Self> {
        let label = "smelt.transcript.fold";
        match value {
            mlua::Value::String(s) if s.to_str()? == "all" => Ok(Self::All),
            mlua::Value::Table(t) => {
                smelt_core::lua::options::validate_keys(&t, &["row", "explicit", "kind"], label)?;
                match (
                    t.get::<Option<crate::smelt_edit::RowIndex>>("row")?,
                    t.get::<Option<String>>("kind")?,
                ) {
                    (Some(row), None) => Ok(Self::Row {
                        row,
                        explicit: t.get::<Option<bool>>("explicit")?.unwrap_or(false),
                    }),
                    (None, Some(kind)) => Ok(Self::Kind(kind)),
                    _ => Err(mlua::Error::external(format!(
                        "{label}: target needs exactly one of `row` or `kind`"
                    ))),
                }
            }
            other => Err(mlua::Error::external(format!(
                "{label}: target must be \"all\", {{ row = n }} or {{ kind = name }}, got {}",
                other.type_name()
            ))),
        }
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let transcript: mlua::Table = smelt.get("transcript")?;
    let m = LuaMod::extend(lua, transcript, "smelt.transcript", Tier::UiHost);
    m.value(
        "win",
        "The transcript window, for key bindings, events and anchoring overlays over the transcript.",
        "smelt.win.Win",
        super::win::LuaWin {
            id: crate::app::TRANSCRIPT_WIN,
        },
    )?;
    let _ = LuaTranscriptStreamOpts::lua_type();
    let navigation_opts_type = LuaTranscriptNavigationOpts::lua_type();
    let _ = LuaTranscriptRevealOpts::lua_type();
    let _ = LuaTranscriptMoveBlockOpts::lua_type();
    let role_type = LuaTranscriptRole::lua_type();
    record_class(LuaClassDecl {
        name: "smelt.transcript.Stream",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.transcript.Stream"),
        doc: "Transcript-shaped streaming renderer for plugin-owned buffers. Append model text deltas and it renders through the same incremental markdown block pipeline as the main transcript.",
        fields: smelt_core::class_methods! {
            "append" => fn(delta: String) -> (), "Queue one received assistant text delta for grapheme-safe, frame-paced display. Callback delivery is immediate; finish drains pending text and reset discards it.",
            "finish" => fn(final_text: Option<String>) -> (), "Finalize the streaming block. If `final_text` is provided and differs from the streamed text, the final text is rendered instead.",
            "user" => fn(text: String) -> (), "Finalize the current answer and append a user message, drawn as in the transcript. The next deltas stream into a new answer below it.",
            "discard" => fn() -> (), "Drop the answer being streamed and keep everything before it.",
            "reset" => fn() -> (), "Clear the stream and the target buffer.",
            "width" => fn(width: Option<u16>) -> Option<u16>, "Read or set the render width in terminal cells.",
        },
    });
    record_class(LuaClassDecl {
        name: "smelt.transcript.Target",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.transcript.Target"),
        doc: "Stable semantic transcript navigation target. Pass the target directly to `smelt.transcript.reveal`; internal record coordinates are intentionally hidden.",
        fields: vec![
            LuaClassField { name: "block_id", ty: "integer".into(), optional: false, doc: "Stable transcript block identity." },
            LuaClassField { name: "role", ty: role_type, optional: false, doc: "Semantic block role." },
            LuaClassField { name: "first_line", ty: "string".into(), optional: false, doc: "First source line, suitable for navigation labels." },
        ],
    });
    record_class(LuaClassDecl {
        name: "smelt.transcript.Viewport",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.transcript.Viewport"),
        doc: "Geometry and tail state from one committed transcript projection.",
        fields: vec![
            LuaClassField {
                name: "width",
                ty: "integer".into(),
                optional: false,
                doc: "Outer transcript width in cells.",
            },
            LuaClassField {
                name: "height",
                ty: "integer".into(),
                optional: false,
                doc: "Transcript viewport height in rows.",
            },
            LuaClassField {
                name: "content_width",
                ty: "integer".into(),
                optional: false,
                doc: "Inner content width after gutters and scrollbar reservation.",
            },
            LuaClassField {
                name: "scrollable",
                ty: "boolean".into(),
                optional: false,
                doc: "Whether transcript content exceeds the viewport height.",
            },
            LuaClassField {
                name: "following_tail",
                ty: "boolean".into(),
                optional: false,
                doc: "Whether new content keeps the viewport pinned to the tail.",
            },
            LuaClassField {
                name: "at_top",
                ty: "boolean".into(),
                optional: false,
                doc: "Whether the committed viewport is at the transcript top.",
            },
            LuaClassField {
                name: "at_bottom",
                ty: "boolean".into(),
                optional: false,
                doc: "Whether the committed viewport is at the current transcript bottom.",
            },
        ],
    });
    record_class(LuaClassDecl {
        name: "smelt.transcript.Cursor",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.transcript.Cursor"),
        doc: "Visible transcript cursor position relative to the committed viewport.",
        fields: vec![LuaClassField {
            name: "viewport_row",
            ty: "integer".into(),
            optional: false,
            doc: "Zero-based row inside the transcript viewport.",
        }],
    });
    record_class(LuaClassDecl {
        name: "smelt.transcript.View",
        visibility: smelt_core::lua::doc::visibility_for_type("smelt.transcript.View"),
        doc: "Immutable committed transcript view delivered to `watch_view`. Navigation methods resolve from this exact semantic viewport anchor.",
        fields: vec![
            LuaClassField { name: "revision", ty: "integer".into(), optional: false, doc: "Monotonic revision of observable committed transcript state." },
            LuaClassField { name: "window", ty: "smelt.win.Win".into(), optional: false, doc: "Transcript window handle for overlay anchoring." },
            LuaClassField { name: "viewport", ty: "smelt.transcript.Viewport".into(), optional: false, doc: "Committed viewport geometry and tail state." },
            LuaClassField { name: "focused", ty: "boolean".into(), optional: false, doc: "Whether the transcript currently owns the visible cursor." },
            LuaClassField { name: "cursor", ty: "smelt.transcript.Cursor".into(), optional: true, doc: "Visible transcript cursor position, or nil when the transcript does not own a visible cursor." },
            LuaClassField { name: "previous_block", ty: format!("fun(opts: {navigation_opts_type}?): smelt.transcript.Target?"), optional: false, doc: "Return the nearest actionable matching block when moving backward from this view. A matching block containing the viewport top is returned; one beginning exactly at the top is skipped." },
            LuaClassField { name: "next_block", ty: format!("fun(opts: {navigation_opts_type}?): smelt.transcript.Target?"), optional: false, doc: "Return the nearest actionable matching block when moving forward from this view." },
        ],
    });
    m.fn_(
        "stream",
        "Create a transcript-shaped streaming renderer for `buf`. The returned object feeds deltas through the same incremental markdown parser and renderer used by the main transcript.",
        &["buf", "opts"],
        |_, (buf, opts): (LuaBuf, Option<LuaTranscriptStreamOpts>)| -> LuaResult<LuaTranscriptStream> {
            LuaTranscriptStream::new(buf, opts)
        },
    )?;
    m.declaration_fn(
        "loaded_text_expensive",
        "Return the currently materialized transcript display text as a single newline-joined string. While a background window load is pending, the no-callback form can return an empty string. Pass `callback` to receive the loaded window's text once the load completes without blocking Lua; the callback is retained for one invocation and the immediate return is an empty string. Prefer `rows(start, count)` for bounded display reads.",
        &["callback"],
        |_, callback: Option<LuaCallback<(String,), ()>>| -> LuaResult<String> {
            if let Some(callback) = callback {
                crate::lua::with_app(|app| {
                    app.request_transcript_detail(TranscriptDetailKind::LoadedText, callback.into_inner())
                })?;
                return Ok(String::new());
            }
            Ok(crate::lua::try_with_app(|app| app.materialize_loaded_transcript_display_rows_expensive().join("\n"))
                .unwrap_or_default())
        },
    )?;
    m.live_only_fn(
        "focus",
        "Focus the transcript for reading. Keep the current view when scrolled back, or land on the last line when following output. Returns false when focus cannot move there.",
        &[],
        |_, ()| crate::lua::with_app(|app| app.focus_transcript()),
    )?;
    m.declaration_fn(
        "is_empty",
        "Return `true` when the transcript history holds no blocks (user, assistant, thinking, tool, exec, code, compacted). Reads `transcript.history` directly, so unlike `loaded_blocks_expensive()` it works before the first frame projects and is the right signal for empty-state plugins (logo splash, onboarding hints).",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(crate::lua::try_with_app(|app| app.conversation.transcript().is_empty()).unwrap_or(true))
        },
    )?;
    m.declaration_fn(
        "loaded_blocks_expensive",
        "Return loaded transcript blocks as `{ record_index, block_id, role, first_row, rows, first_line, streaming }`. While a background window load is pending, the no-callback form can return an empty table. Pass `callback` to receive the loaded window's blocks once the load completes without blocking Lua; the callback is retained for one invocation and the immediate return is an empty table. `record_index` is the block's position in the whole transcript but is not a navigation handle; use committed view targets with `reveal`. Prefer `visible_blocks()` when possible.",
        &["callback"],
        |lua, callback: Option<LuaCallback<(mlua::Table,), ()>>| -> LuaResult<mlua::Table> {
            if let Some(callback) = callback {
                crate::lua::with_app(|app| {
                    app.request_transcript_detail(TranscriptDetailKind::LoadedBlocks, callback.into_inner())
                })?;
                return lua.create_table();
            }
            let snaps = crate::lua::try_with_app(|app| app.loaded_transcript_block_snapshots())
                .unwrap_or_default();
            let out = lua.create_table_with_capacity(snaps.len(), 0)?;
            for (i, snap) in snaps.into_iter().enumerate() {
                out.set(i + 1, block_snapshot_table(lua, snap)?)?;
            }
            Ok(out)
        },
    )?;
    m.declaration_fn(
        "visible_blocks",
        "Return transcript blocks materialized in the current visible projection as `{ record_index, block_id, role, first_row, rows, first_line, streaming, rect?, top? }` entries. `rect` is `{ x, y, width, height }`: the screen cells of the block's rows that are on screen, inside the transcript's gutter and padding. `top` is the block row shown at `rect.y`, nonzero when the view cuts off the start of the block, so screen row `y` shows block row `top + y - rect.y`. Both are absent while the block is scrolled out of view. Called from a paint, it matches the frame being painted. Unlike `loaded_blocks_expensive()`, this does not force loaded-window block layout beyond the visible projection.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let blocks = crate::lua::try_with_app(|app| app.visible_transcript_blocks())
                .unwrap_or_default();
            let out = lua.create_table_with_capacity(blocks.len(), 0)?;
            for (i, visible) in blocks.into_iter().enumerate() {
                let t = block_snapshot_table(lua, visible.block)?;
                if let Some(on_screen) = visible.screen {
                    t.set("rect", crate::lua::parse::rect_to_lua(lua, on_screen.rect)?)?;
                    t.set("top", on_screen.top)?;
                }
                out.set(i + 1, t)?;
            }
            Ok(out)
        },
    )?;
    m.declaration_fn(
        "rows",
        "Return rendered transcript display rows in `[start, start + count)`, materializing only the bounded range needed for the query. Rows outside the loaded record window are returned as empty strings until a window load brings their records in.",
        &["start", "count"],
        |lua, (start, count): (crate::smelt_edit::RowIndex, crate::smelt_edit::RowIndex)| -> LuaResult<mlua::Table> {
            let rows = crate::lua::try_with_app(|app| app.transcript_visible_rows(start, count))
                .unwrap_or_default();
            let out = lua.create_table_with_capacity(rows.len(), 0)?;
            for (i, row) in rows.into_iter().enumerate() {
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;
    m.declaration_fn(
        "view",
        "Return the latest committed transcript view, or nil before the first projection. The returned snapshot remains immutable; use `watch_view` to observe later revisions.",
        &[],
        |_, ()| -> LuaResult<Option<LuaTranscriptView>> {
            Ok(crate::lua::try_with_app(|app| {
                app.conversation.committed_transcript_view().map(LuaTranscriptView::new)
            })
            .flatten())
        },
    )?;
    m.declaration_fn(
        "watch_view",
        "Observe committed transcript views after layout settles and before paint, at most once per frame. Receives an immutable View and runs again only when observable view or navigation state changes. Root layout changes requested by a watcher apply next frame. Returns a removable registration.",
        &["callback"],
        |lua, callback: LuaCallback<(LuaTranscriptView,), ()>| -> LuaResult<LuaReg> {
            let shared = super::current_shared(lua)?;
            let id = shared
                .transcript_view_watchers
                .register(lua, callback.into_inner())?;
            let watchers = std::sync::Arc::clone(&shared.transcript_view_watchers);
            Ok(LuaReg::new(move || watchers.remove(id)))
        },
    )?;
    m.live_only_fn(
        "reveal",
        "Reveal a semantic transcript `target` returned by a committed view. Targets are validated against their originating session and block identity before the projection changes. `opts.align` currently accepts `top`; `opts.top_padding` reserves rows above the target and defaults to the `top_inset`; `opts.move_cursor` defaults to true and puts the cursor at the start of the target's text.",
        &["target", "opts"],
        |_, (target, opts): (LuaTranscriptTarget, Option<LuaTranscriptRevealOpts>)| -> LuaResult<bool> {
            let opts = opts.unwrap_or_default();
            let align = opts.align.unwrap_or(LuaTranscriptRevealAlign::Top);
            let move_cursor = opts.move_cursor.unwrap_or(true);
            Ok(crate::lua::try_with_app(|app| {
                let top_padding = opts.top_padding.unwrap_or_else(|| app.transcript_top_inset());
                match align {
                    LuaTranscriptRevealAlign::Top => app.conversation.session().id == target.session_id
                        && app.reveal_transcript_target_at_top(target.record_index,
                        target.block_id,
                        top_padding,
                        move_cursor),
                }
            }).unwrap_or(false))
        },
    )?;
    m.declaration_fn(
        "top_inset",
        "Set the minimum rows above transcript navigation targets. Reserving overlays can increase this inset; overlapping reservations are not added together. Defaults to zero.",
        &["rows"],
        |lua, rows: crate::smelt_edit::RowIndex| -> LuaResult<()> {
            let shared = super::current_shared(lua)?;
            shared.transcript_top_inset.store(rows, std::sync::atomic::Ordering::Release);
            Ok(())
        },
    )?;
    m.declaration_fn(
        "block_kind",
        "Bind the block-motion key `key`, a single character, to transcript blocks with any of `roles`. With vim, `[` followed by the key jumps to the previous such block and `]` followed by it to the next, with a count. An empty `roles` removes the binding.",
        &["key", "roles"],
        |lua, (key, roles): (String, Vec<LuaTranscriptRole>)| -> LuaResult<()> {
            let mut chars = key.chars();
            let (Some(key), None) = (chars.next(), chars.next()) else {
                return Err(mlua::Error::runtime(
                    "smelt.transcript.block_kind: `key` must be a single character",
                ));
            };
            let shared = super::current_shared(lua)?;
            let mut kinds = shared
                .transcript_block_kinds
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if roles.is_empty() {
                kinds.remove(&key);
            } else {
                kinds.insert(key, roles.into_iter().map(LuaTranscriptRole::as_str).collect());
            }
            Ok(())
        },
    )?;
    m.live_only_fn(
        "move_block",
        "Move the focused transcript cursor to the previous block, or the next with `opts.forward`, of the kind bound to `kind` by `block_kind`; vim's `[kind` and `]kind`. With no block that way the cursor stays put. Returns false when the transcript is not focused, so a keymap handler can fall through.",
        &["kind", "opts"],
        |_, (kind, opts): (String, Option<LuaTranscriptMoveBlockOpts>)| -> LuaResult<bool> {
            let mut chars = kind.chars();
            let (Some(kind), None) = (chars.next(), chars.next()) else {
                return Err(mlua::Error::runtime(
                    "smelt.transcript.move_block: `kind` must be a single character",
                ));
            };
            let opts = opts.unwrap_or_default();
            let motion = crate::smelt_edit::BlockMotion {
                kind,
                forward: opts.forward.unwrap_or(false),
            };
            let count = opts.count.unwrap_or(1) as usize;
            crate::lua::with_app(|app| {
                app.move_transcript_block(motion, count)
            })
        },
    )?;
    m.fn_(
        "follow_tail",
        "Jump the transcript to its semantic tail and enable tail-follow mode.",
        &[],
        |_, ()| -> LuaResult<()> {
            crate::lua::with_app(|app| {
                crate::lua::ui_ops::scroll_window(
                    app,
                    crate::app::TRANSCRIPT_WIN,
                    crate::app::transcript_scroll::WindowScrollCommand::Tail,
                );
            })
        },
    )?;
    m.declaration_fn(
        "image_at_cursor",
        "Return the image under the transcript cursor: the one behind an image label of a user message, or the one a tool block shows as its `display_content` field named `image`. Nil if absent.",
        &[],
        |_, ()| -> LuaResult<Option<super::image::LuaImage>> {
            Ok(crate::lua::try_with_app(|app| app.transcript_image_at_cursor())
                .flatten()
                .map(super::image::LuaImage))
        },
    )?;
    m.declaration_fn(
        "output_at_row",
        r#"Return the complete output of the block at absolute display row `row`, or of the block under the transcript cursor when `row` is nil, as `{ title, text, mode }`: a finished tool call's result (an agent's report when it has one), a shell command's output, or what a delivery brings. `mode` is the `smelt.buf.new` mode that renders `text`, `"ansi"` or `"markdown"`. Nil for blocks without output and outside the transcript. Unlike renderer metadata, `text` is the whole output, so read it only on demand."#,
        &["row"],
        |lua, row: Option<crate::smelt_edit::RowIndex>| -> LuaResult<Option<mlua::Table>> {
            let Some(output) =
                crate::lua::try_with_app(|app| app.transcript_output_at_row(row)).flatten()
            else {
                return Ok(None);
            };
            let table = lua.create_table_with_capacity(0, 3)?;
            table.set("title", output.title)?;
            table.set("text", output.text)?;
            table.set(
                "mode",
                match output.format {
                    smelt_transcript::transcript_model::OutputFormat::Ansi => "ansi",
                    smelt_transcript::transcript_model::OutputFormat::Markdown => "markdown",
                },
            )?;
            Ok(Some(table))
        },
    )?;
    m.live_only_fn(
        "fold",
        "Apply a fold action (`toggle`, `peek`, `open` or `close`) to `target` and return whether anything changed. `target` is `\"all\"` for every render node, `{ row = n }` for the node at absolute display row `n` (add `explicit = true` to require a collapsed summary or elision row), or `{ kind = name }` for every block of that kind, such as `\"thinking\"`. On several nodes, `toggle` opens them all when any is folded and closes them all otherwise.",
        &["target", "action"],
        |_, (target, action): (mlua::Value, String)| -> LuaResult<bool> {
            use smelt_view::transcript_buf::FoldActivation;
            let target = FoldTarget::from_lua(target)?;
            let action = fold_action(&action)?;
            Ok(crate::lua::try_with_app(|app| match target {
                FoldTarget::All => app.fold_all_transcript_nodes(action),
                FoldTarget::Row { row, explicit } => {
                    let activation = if explicit {
                        FoldActivation::ExplicitTargetOnly
                    } else {
                        FoldActivation::AnyNodeRow
                    };
                    app.fold_transcript_node_at_row(row, action, activation)
                }
                FoldTarget::Kind(kind) => app.fold_transcript_block_kind(&kind, action),
            })
            .unwrap_or(false))
        },
    )?;
    Ok(())
}
