//! `smelt.layout` - declarative, width-independent content layout returned from Lua display callbacks.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;
use protocol::SpanStyle;
use smelt_transcript::content::block_layout::{
    BlockLayout, CapKeep, CapMarker, CapSpec, CodeSpec, Constraint, ContentDiffSpec,
    ContentRenderSpec, ContentSpec, DiffSpec, FileViewSpec, GroupChildPart, GutterSpec, HboxItem,
    ImageSpec, LineSpec, LuaLeaf, MarkdownSpec, PanelSpec, RefreshSpec, RowPrefixSpec, RunsSpec,
    SeparatorSpec, TextSpec,
};

pub struct LuaBlockLayout(pub BlockLayout);

impl mlua::UserData for LuaBlockLayout {}

fn layout_from_value(value: mlua::Value, name: &str) -> LuaResult<BlockLayout> {
    match value {
        mlua::Value::UserData(ud) => Ok(ud.borrow::<LuaBlockLayout>()?.0.clone()),
        other => Err(mlua::Error::external(format!(
            "smelt.layout.{name}: expected layout userdata, got {}",
            other.type_name()
        ))),
    }
}

fn collect_vbox_items(items: mlua::Table) -> LuaResult<Vec<BlockLayout>> {
    let mut out = Vec::new();
    for entry in items.sequence_values::<mlua::AnyUserData>() {
        let ud = entry?;
        let layout = ud.borrow::<LuaBlockLayout>()?;
        out.push(layout.0.clone());
    }
    Ok(out)
}

fn collect_hbox_items(items: mlua::Table) -> LuaResult<Vec<HboxItem>> {
    let mut out = Vec::new();
    for entry in items.sequence_values::<mlua::Value>() {
        let value = entry?;
        let item = match value {
            mlua::Value::UserData(ud) => {
                let layout = ud.borrow::<LuaBlockLayout>()?;
                HboxItem {
                    constraint: Constraint::Fill(1),
                    layout: layout.0.clone(),
                    copy_owner: false,
                }
            }
            mlua::Value::Table(t) => {
                let layout_ud: mlua::AnyUserData = t.get(1)?;
                let layout = layout_ud.borrow::<LuaBlockLayout>()?.0.clone();
                let cols: Option<u16> = t.get("cols").ok();
                let fit: bool = t.get("fit").unwrap_or(false);
                let weight: Option<u16> = t.get("weight").ok();
                let copy_owner = t.get::<Option<bool>>("copy_owner")?.unwrap_or(false);
                let constraint = if let Some(n) = cols {
                    Constraint::Length(n)
                } else if fit {
                    Constraint::Fit
                } else {
                    Constraint::Fill(weight.unwrap_or(1))
                };
                HboxItem {
                    constraint,
                    layout,
                    copy_owner,
                }
            }
            other => {
                return Err(mlua::Error::external(format!(
                    "smelt.layout.hbox: expected layout userdata or {{ layout, weight=N | cols=N | fit=true, copy_owner=bool }} table, got {}",
                    other.type_name()
                )));
            }
        };
        out.push(item);
    }
    let owner_count = out.iter().filter(|item| item.copy_owner).count();
    if owner_count > 1 {
        return Err(mlua::Error::external(
            "smelt.layout.hbox: only one item may set copy_owner=true",
        ));
    }
    if owner_count == 0 {
        if let Some(first) = out.first_mut() {
            first.copy_owner = true;
        }
    }
    Ok(out)
}

/// Check `opts` keys and read its `style` field as a `smelt.Style`.
fn opts_style(opts: Option<&mlua::Table>, keys: &[&str], name: &str) -> LuaResult<SpanStyle> {
    let Some(opts) = opts else {
        return Ok(SpanStyle::default());
    };
    let label = format!("smelt.layout.{name}");
    crate::lua::options::validate_keys(opts, keys, &label)?;
    crate::lua::span_style_from_lua(opts.get("style")?, &label)
}

fn opt<T: FromLua>(opts: Option<&mlua::Table>, key: &str) -> LuaResult<Option<T>> {
    match opts {
        Some(opts) => opts.get::<Option<T>>(key),
        None => Ok(None),
    }
}

fn cap_edge_marker(value: Option<&str>) -> LuaResult<Option<CapMarker>> {
    match value {
        None => Ok(None),
        Some("above") => Ok(Some(CapMarker::Above)),
        Some("below") => Ok(Some(CapMarker::Below)),
        Some(other) => Err(mlua::Error::external(format!(
            "smelt.layout.cap: invalid marker `{other}` for edge cap (expected `above`, `below`, or nil)"
        ))),
    }
}

fn cap_middle_marker(value: Option<&str>) -> LuaResult<bool> {
    match value {
        None => Ok(false),
        Some("middle") => Ok(true),
        Some(other) => Err(mlua::Error::external(format!(
            "smelt.layout.cap: invalid marker `{other}` for head_tail cap (expected `middle` or nil)"
        ))),
    }
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "layout",
        "Declarative, width-independent content layout primitives for transcript/tool display.",
        Tier::Host,
    )?;
    m.private_fn(
        "__is_node",
        &["value"],
        |_, value: mlua::Value| -> LuaResult<bool> {
            Ok(matches!(value, mlua::Value::UserData(ud) if ud.is::<LuaBlockLayout>()))
        },
    )?;
    m.fn_(
        "text",
        "Plain text layout leaf. `opts.style` is a `smelt.Style`; without it, text renders dimmed. `opts.ansi = true` enables ANSI parsing. Wrapping is computed by the transcript at the current width.",
        &["content", "opts"],
        |_, (content, opts): (String, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let style = opts_style(opts.as_ref(), &["style", "ansi"], "text")?;
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Text(TextSpec {
                content,
                style,
                ansi: opt(opts.as_ref(), "ansi")?.unwrap_or(false),
            }))))
        },
    )?;
    m.fn_(
        "content",
        "Opaque transcript content leaf. `content_id` comes from renderer metadata and is resolved by Rust without exposing the complete payload to Lua. `opts.format` is `text` (default), `markdown`, `code`, or `file`; text accepts `style` (a `smelt.Style`; dimmed without it) and `ansi`, Markdown accepts `dim`, `italic`, and `inline`, code accepts `lang`, and file accepts `path` plus an optional `lang` override.",
        &["content_id", "opts"],
        |_, (content_id, opts): (u64, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.as_ref();
            let format = opt::<String>(opts, "format")?.unwrap_or_else(|| "text".to_string());
            let keys: &[&str] = match format.as_str() {
                "text" => &["format", "style", "ansi"],
                "markdown" => &["format", "dim", "italic", "inline"],
                "code" => &["format", "lang"],
                "file" => &["format", "path", "lang"],
                _ => {
                    return Err(mlua::Error::external(
                        "smelt.layout.content: opts.format must be text, markdown, code, or file",
                    ));
                }
            };
            let style = opts_style(opts, keys, "content")?;
            let render = match format.as_str() {
                "text" => ContentRenderSpec::Text {
                    style,
                    ansi: opt(opts, "ansi")?.unwrap_or(false),
                },
                "markdown" => ContentRenderSpec::Markdown {
                    dim: opt(opts, "dim")?.unwrap_or(false),
                    italic: opt(opts, "italic")?.unwrap_or(false),
                    inline: opt(opts, "inline")?.unwrap_or(false),
                },
                "code" => ContentRenderSpec::Code {
                    lang: opt(opts, "lang")?.unwrap_or_default(),
                    cache: Default::default(),
                },
                _ => ContentRenderSpec::File {
                    path: opt(opts, "path")?.unwrap_or_default(),
                    lang: opt(opts, "lang")?,
                    cache: Default::default(),
                },
            };
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Content(
                ContentSpec {
                    id: smelt_transcript::transcript_content::ContentId::new(content_id),
                    render,
                },
            ))))
        },
    )?;
    m.fn_(
        "content_diff",
        "Retained diff leaf. `old_content_id` and `new_content_id` come from transcript renderer metadata and are resolved by Rust without exposing source payloads to Lua. `opts.anchor_content_id` optionally identifies the edited source fragment, `opts.path` selects syntax, `opts.lang` overrides path-based syntax, and `opts.full_file` marks complete before/after files.",
        &["old_content_id", "new_content_id", "opts"],
        |_, (old_content_id, new_content_id, opts): (u64, u64, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let anchor_id = opts
                .as_ref()
                .and_then(|table| table.get::<Option<u64>>("anchor_content_id").ok().flatten())
                .map(smelt_transcript::transcript_content::ContentId::new);
            let path = opts
                .as_ref()
                .and_then(|table| table.get::<Option<String>>("path").ok().flatten())
                .unwrap_or_default();
            let lang = opts
                .as_ref()
                .and_then(|table| table.get::<Option<String>>("lang").ok().flatten());
            let full_file = opts
                .as_ref()
                .and_then(|table| table.get::<Option<bool>>("full_file").ok().flatten())
                .unwrap_or(false);
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::ContentDiff(
                ContentDiffSpec {
                    old_id: smelt_transcript::transcript_content::ContentId::new(old_content_id),
                    new_id: smelt_transcript::transcript_content::ContentId::new(new_content_id),
                    anchor_id,
                    path,
                    lang,
                    full_file,
                },
            ))))
        },
    )?;
    m.fn_(
        "group_children",
        "Child layouts for expanded transcript groups. Pass `{ part = \"tool_header\" }` in any group view to show only the original tool headers, without output or gaps. Non-tool children are skipped.",
        &["opts"],
        |_, opts: Option<mlua::Table>| -> LuaResult<LuaBlockLayout> {
            if let Some(opts) = &opts {
                crate::lua::options::validate_keys(opts, &["part"], "smelt.layout.group_children")?;
            }
            let part = match opt::<String>(opts.as_ref(), "part")?.as_deref() {
                None => GroupChildPart::Full,
                Some("tool_header") => GroupChildPart::ToolHeader,
                Some(part) => return Err(mlua::Error::external(format!("smelt.layout.group_children: unknown part `{part}`"))),
            };
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::GroupChildren(part))))
        },
    )?;
    m.fn_(
        "runs",
        "Styled inline text layout leaf. `lines` is a string or a list of lines, each a string or a list of `smelt.Span` (`{ text, style?, syntax?, selectable?, title_suffix? }`). `opts.style` is a `smelt.Style` under every span; span styles stack on top. `opts.continuation_indent` indents soft-wrapped continuation rows by display columns. `opts.max_rows` shows at most that many rows; when the text needs more, the last row shown ends with `…`. `opts.tail` is a list of `smelt.Span` shown after the text that the cut never hides: it follows the `…`. `opts.note` is a list of `smelt.Span` after the tail. Each field stays together if it fits on a fresh row; wider fields wrap at spaces. When the last row shown leaves too little room, the text and the note share it, ending cut text with `…`.",
        &["lines", "opts"],
        |_, (lines, opts): (mlua::Value, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let style = opts_style(
                opts.as_ref(),
                &["style", "continuation_indent", "max_rows", "tail", "note"],
                "runs",
            )?;
            let max_rows: Option<u16> = opt(opts.as_ref(), "max_rows")?;
            if max_rows == Some(0) {
                return Err(mlua::Error::external(
                    "smelt.layout.runs: `max_rows` must be positive",
                ));
            }
            let spans = |key: &str| -> LuaResult<Vec<protocol::StyledSpan>> {
                match opt::<mlua::Value>(opts.as_ref(), key)? {
                    Some(spans) => crate::lua::styled_line_from_lua(spans, "smelt.layout.runs"),
                    None => Ok(Vec::new()),
                }
            };
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Runs(RunsSpec {
                lines: crate::lua::styled_lines_from_lua(lines, "smelt.layout.runs")?,
                style,
                continuation_indent: opt(opts.as_ref(), "continuation_indent")?.unwrap_or(0),
                max_rows,
                tail: spans("tail")?,
                note: spans("note")?,
                syntax_highlights: Default::default(),
            }))))
        },
    )?;
    m.fn_(
        "line",
        "Single styled line layout leaf. `spans` is a string or a list of `smelt.Span`; unlike `runs`, this does not wrap. `opts.style` is a `smelt.Style` under every span; span styles stack on top. A nonempty span list whose spans are all `selectable = false` is decorative: copying skips the row and its newline unless layout composition adds selectable cells or source text.",
        &["spans", "opts"],
        |_, (spans, opts): (mlua::Value, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let style = opts_style(opts.as_ref(), &["style"], "line")?;
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Line(LineSpec {
                spans: crate::lua::styled_line_from_lua(spans, "smelt.layout.line")?,
                style,
                syntax_highlights: Default::default(),
            }))))
        },
    )?;
    m.fn_(
        "markdown",
        "Markdown layout leaf. `opts.dim` dims all spans; `opts.italic` italicizes inline-mode spans; `opts.inline = true` preserves line-by-line inline markdown without block parsing.",
        &["content", "opts"],
        |_, (content, opts): (String, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.as_ref();
            if let Some(opts) = opts {
                crate::lua::options::validate_keys(
                    opts,
                    &["dim", "italic", "inline"],
                    "smelt.layout.markdown",
                )?;
            }
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Markdown(MarkdownSpec {
                content,
                dim: opt(opts, "dim")?.unwrap_or(false),
                italic: opt(opts, "italic")?.unwrap_or(false),
                inline: opt(opts, "inline")?.unwrap_or(false),
            }))))
        },
    )?;
    m.fn_(
        "code",
        "Syntax-highlighted code layout leaf. `opts.lang` supplies the language name.",
        &["content", "opts"],
        |_, (content, opts): (String, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let lang = opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("lang").ok().flatten())
                .unwrap_or_default();
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Code(CodeSpec {
                content,
                lang,
            }))))
        },
    )?;
    m.fn_(
        "refresh",
        "Return `child` unchanged while requesting that its containing top-level transcript node be rendered again after `opts.after_ms`. The positive delay is declarative cache metadata and does not affect measurement, rendering, or selection.",
        &["child", "opts"],
        |_, (child, opts): (mlua::Value, mlua::Table)| -> LuaResult<LuaBlockLayout> {
            let child = layout_from_value(child, "refresh")?;
            let after_ms = opts.get::<Option<u64>>("after_ms")?.ok_or_else(|| {
                mlua::Error::external("smelt.layout.refresh: opts.after_ms is required")
            })?;
            if after_ms == 0 {
                return Err(mlua::Error::external(
                    "smelt.layout.refresh: opts.after_ms must be positive",
                ));
            }
            Ok(LuaBlockLayout(BlockLayout::Refresh {
                child: Box::new(child),
                spec: RefreshSpec { after_ms },
            }))
        },
    )?;
    m.fn_(
        "separator",
        "Full-width horizontal separator. `opts.label` is centered in the row and is a string or a list of `smelt.Span`; generated line fill is chrome and is not searchable/selectable unless `opts.selectable` is true. `opts.style` is a `smelt.Style` for the fill and the label; it defaults to `{ dim = true }`.",
        &["opts"],
        |_, opts: Option<mlua::Table>| -> LuaResult<LuaBlockLayout> {
            let opts = opts.as_ref();
            let has_style = opts.is_some_and(|t| t.contains_key("style").unwrap_or(false));
            let style = opts_style(opts, &["label", "style", "selectable"], "separator")?;
            let style = if has_style {
                style
            } else {
                SpanStyle {
                    dim: true,
                    ..SpanStyle::default()
                }
            };
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Separator(
                SeparatorSpec {
                    label: crate::lua::styled_line_from_lua(
                        opt(opts, "label")?.unwrap_or(mlua::Value::Nil),
                        "smelt.layout.separator",
                    )?,
                    style,
                    selectable: opt(opts, "selectable")?.unwrap_or(false),
                },
            ))))
        },
    )?;
    m.fn_(
        "panel",
        "Render `child` inside a full-width background panel. `opts.style` is a `smelt.Style` for the panel; the fill takes the background of `style.bg`, else of `style.hl_group`, else of `Normal`. `opts.padding` defaults to 1 cell/row.",
        &["child", "opts"],
        |_, (child, opts): (mlua::Value, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let child = layout_from_value(child, "panel")?;
            let style = opts_style(opts.as_ref(), &["style", "padding"], "panel")?;
            Ok(LuaBlockLayout(BlockLayout::Panel {
                child: Box::new(child),
                spec: PanelSpec {
                    style,
                    padding: opt(opts.as_ref(), "padding")?.unwrap_or(1),
                },
            }))
        },
    )?;
    m.fn_(
        "style",
        "Apply an inherited `smelt.Style` to a child layout. Child spans stack their own styles on top.",
        &["child", "style"],
        |_, (child, style): (mlua::Value, mlua::Value)| -> LuaResult<LuaBlockLayout> {
            let child = layout_from_value(child, "style")?;
            Ok(LuaBlockLayout(BlockLayout::Style {
                child: Box::new(child),
                spec: crate::lua::span_style_from_lua(style, "smelt.layout.style")?,
            }))
        },
    )?;
    let diff_context = std::sync::Arc::clone(shared);
    m.fn_(
        "diff",
        "Inline-diff render directive. The worker renders the diff directly into the block buffer. `opts.old`, `opts.new` are the before/after strings; `opts.path` picks syntax via extension; `opts.anchor` (defaults to `opts.old`) is the diff-view anchor; `opts.lang` overrides path-based syntax; `opts.full_file` treats `opts.old` as the complete pre-edit file for stable previews after writes.",
        &["opts"],
        move |_, opts: mlua::Table| -> LuaResult<LuaBlockLayout> {
            let old: String = opts.get::<Option<String>>("old")?.unwrap_or_default();
            let new: String = opts.get::<Option<String>>("new")?.unwrap_or_default();
            let path: String = opts.get::<Option<String>>("path")?.unwrap_or_default();
            let anchor: String = opts
                .get::<Option<String>>("anchor")?
                .unwrap_or_else(|| old.clone());
            let lang: Option<String> = opts.get::<Option<String>>("lang")?;
            let full_file = opts.get::<Option<bool>>("full_file")?.unwrap_or(false);
            let base = if full_file {
                old.clone()
            } else {
                std::fs::read_to_string(diff_context.resolve_project_path(&path))
                    .unwrap_or_default()
            };
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Diff(DiffSpec {
                old,
                new,
                path,
                anchor,
                lang,
                full_file,
                base,
            }))))
        },
    )?;
    m.fn_(
        "file_view",
        "Syntax-highlighted file-view render directive. Uses a single line-number column and no diff bg. `opts.content` is the source text; `opts.path` picks syntax via extension; `opts.lang` overrides path-based syntax.",
        &["opts"],
        |_, opts: mlua::Table| -> LuaResult<LuaBlockLayout> {
            let content: String = opts.get::<Option<String>>("content")?.unwrap_or_default();
            let path: String = opts.get::<Option<String>>("path")?.unwrap_or_default();
            let lang: Option<String> = opts.get::<Option<String>>("lang")?;
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::FileView(
                FileViewSpec {
                    content,
                    path,
                    lang,
                },
            ))))
        },
    )?;
    m.fn_(
        "image",
        "Image render directive for a display snapshot from `smelt.image.display_snapshot_async`, returned as a tool `display_content` field and passed by its `content_id`. The snapshot is fitted to the available width and `opts.max_rows`; it shows as full-resolution Kitty graphics when the terminal supports them and colored half-blocks otherwise, with `opts.label` when the snapshot cannot be decoded. Copying the image yields `opts.source`.",
        &["content_id", "opts"],
        |_, (id, opts): (u64, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let field = |name: &str| -> LuaResult<Option<String>> {
                match &opts {
                    Some(t) => t.get::<Option<String>>(name),
                    None => Ok(None),
                }
            };
            let max_rows = match &opts {
                Some(t) => t.get::<Option<u16>>("max_rows")?,
                None => None,
            };
            Ok(LuaBlockLayout(BlockLayout::Leaf(LuaLeaf::Image(
                ImageSpec {
                    id: smelt_transcript::transcript_content::ContentId::new(id),
                    label: field("label")?.unwrap_or_else(|| "[image]".into()),
                    source: field("source")?.unwrap_or_default(),
                    max_rows,
                },
            ))))
        },
    )?;
    m.fn_(
        "empty",
        "Explicit zero-row layout node. Use this instead of returning nil when a renderer intentionally hides content.",
        &[],
        |_, ()| -> LuaResult<LuaBlockLayout> { Ok(LuaBlockLayout(BlockLayout::Empty)) },
    )?;
    m.fn_(
        "gutter",
        "Render `child` with an explicit non-selectable gutter prefix on each emitted row. `opts.text` defaults to two spaces. The prefix consumes display width before wrapping/measuring the child; `opts.styled = true` lets row-level styles include the prefix.",
        &["child", "opts"],
        |_, (child, opts): (mlua::Value, Option<mlua::Table>)| -> LuaResult<LuaBlockLayout> {
            let child = layout_from_value(child, "gutter")?;
            let text = opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("text").ok().flatten())
                .unwrap_or_else(|| "  ".to_string());
            let styled = opts
                .as_ref()
                .and_then(|t| t.get::<Option<bool>>("styled").ok().flatten())
                .unwrap_or(false);
            Ok(LuaBlockLayout(BlockLayout::Gutter {
                child: Box::new(child),
                spec: GutterSpec { text, styled },
            }))
        },
    )?;
    m.fn_(
        "row_prefix",
        "Apply row chrome to `child` after the child has produced rows. `opts.first` is a styled line or string for row 1; `opts.rest` is used for every later row and defaults to `opts.first`. Prefix spans keep their own `selectable` flags: set `selectable = false` for pure chrome, leave it true for copyable labels. The widest prefix consumes display width before wrapping/measuring the child, so prefixed rows stay within the layout width. Put this outside `layout.cap` when cap markers should inherit the same row chrome.",
        &["child", "opts"],
        |_, (child, opts): (mlua::Value, mlua::Table)| -> LuaResult<LuaBlockLayout> {
            let child = layout_from_value(child, "row_prefix")?;
            let first_value: mlua::Value = opts.get("first")?;
            let rest_value: mlua::Value = opts.get("rest")?;
            let first = crate::lua::styled_line_from_lua(
                first_value,
                "smelt.layout.row_prefix",
            )?;
            let rest = if matches!(rest_value, mlua::Value::Nil) {
                first.clone()
            } else {
                crate::lua::styled_line_from_lua(
                    rest_value,
                    "smelt.layout.row_prefix",
                )?
            };
            Ok(LuaBlockLayout(BlockLayout::RowPrefix {
                child: Box::new(child),
                spec: RowPrefixSpec { first, rest },
            }))
        },
    )?;
    m.fn_(
        "cap",
        "Cap a child by rendered rows. `opts.rows` is numeric; `opts.keep` is `head`, `tail`, or `head_tail`; edge caps accept `opts.marker = \"above\" | \"below\"` and show one extra row rather than a marker that would hide it; `head_tail` uses `opts.head_rows` and accepts `opts.marker = \"middle\"`. `opts.total_rows` may provide the full source row count for clearer tail markers.",
        &["child", "opts"],
        |_, (child, opts): (mlua::Value, mlua::Table)| -> LuaResult<LuaBlockLayout> {
            let child = layout_from_value(child, "cap")?;
            let rows = opts.get::<Option<u16>>("rows")?.unwrap_or(20);
            let total_rows = opts.get::<Option<u64>>("total_rows")?;
            let keep_label = opts
                .get::<Option<String>>("keep")?
                .unwrap_or_else(|| "head".to_string());
            let marker_label = opts.get::<Option<String>>("marker")?;
            let keep = match keep_label.as_str() {
                "head" => CapKeep::Head {
                    marker: cap_edge_marker(marker_label.as_deref())?,
                },
                "tail" => CapKeep::Tail {
                    marker: cap_edge_marker(marker_label.as_deref())?,
                },
                "head_tail" => CapKeep::HeadTail {
                    head: opts.get::<Option<u16>>("head_rows")?.unwrap_or(1),
                    marker: cap_middle_marker(marker_label.as_deref())?,
                },
                other => {
                    return Err(mlua::Error::external(format!(
                        "smelt.layout.cap: invalid keep `{other}` (expected `head`, `tail`, or `head_tail`)"
                    )))
                }
            };
            Ok(LuaBlockLayout(BlockLayout::Cap {
                child: Box::new(child),
                spec: CapSpec {
                    rows,
                    keep,
                    total_rows,
                },
            }))
        },
    )?;
    m.fn_(
        "vbox",
        "Stack `items` vertically into a single block layout. Each item must be a layout userdata produced by a `smelt.layout` primitive.",
        &["items"],
        |_, items: mlua::Table| -> LuaResult<LuaBlockLayout> {
            Ok(LuaBlockLayout(BlockLayout::Vbox(collect_vbox_items(
                items,
            )?)))
        },
    )?;
    m.fn_(
        "hbox",
        "Lay `items` out horizontally. Each entry is either a layout userdata (defaults to fill weight 1) or `{ layout, cols=N }` / `{ layout, weight=N }` / `{ layout, fit=true }` for a fixed, weighted, or renderer-defined intrinsic-width slot. `fit=true` uses unwrapped content width when available, capped by the parent; fixed and fit slots are allocated before fill slots. The first item owns row-level copy metadata by default; set `copy_owner=true` on exactly one item when another column contains the primary copyable content.",
        &["items"],
        |_, items: mlua::Table| -> LuaResult<LuaBlockLayout> {
            Ok(LuaBlockLayout(BlockLayout::Hbox(collect_hbox_items(
                items,
            )?)))
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hbox_entry(lua: &Lua, copy_owner: Option<bool>) -> mlua::Table {
        let entry = lua.create_table().expect("hbox entry");
        entry
            .set(
                1,
                lua.create_userdata(LuaBlockLayout(BlockLayout::Empty))
                    .expect("layout userdata"),
            )
            .expect("entry layout");
        if let Some(copy_owner) = copy_owner {
            entry
                .set("copy_owner", copy_owner)
                .expect("copy_owner flag");
        }
        entry
    }

    #[test]
    fn hbox_defaults_copy_owner_to_first_item() {
        let lua = Lua::new();
        let items = lua.create_table().expect("items");
        items.set(1, hbox_entry(&lua, None)).expect("first item");
        items.set(2, hbox_entry(&lua, None)).expect("second item");

        let items = collect_hbox_items(items).expect("hbox items");

        assert!(items[0].copy_owner);
        assert!(!items[1].copy_owner);
    }

    #[test]
    fn hbox_accepts_one_explicit_copy_owner() {
        let lua = Lua::new();
        let items = lua.create_table().expect("items");
        items
            .set(1, hbox_entry(&lua, Some(false)))
            .expect("first item");
        items
            .set(2, hbox_entry(&lua, Some(true)))
            .expect("second item");

        let items = collect_hbox_items(items).expect("hbox items");

        assert!(!items[0].copy_owner);
        assert!(items[1].copy_owner);
    }

    #[test]
    fn hbox_rejects_multiple_copy_owners() {
        let lua = Lua::new();
        let items = lua.create_table().expect("items");
        items
            .set(1, hbox_entry(&lua, Some(true)))
            .expect("first item");
        items
            .set(2, hbox_entry(&lua, Some(true)))
            .expect("second item");

        let err = collect_hbox_items(items).expect_err("multiple owners must fail");

        assert!(err.to_string().contains("only one item"));
    }
}
