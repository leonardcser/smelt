//! `smelt.layout` - declarative, width-independent content layout returned from Lua display callbacks.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::styled::{LuaSpanStyle, LuaStyledLine, LuaStyledLines};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use protocol::SpanStyle;
use smelt_transcript::content::block_layout::{
    BlockLayout, CapKeep, CapMarker, CapSpec, CodeSpec, Constraint, ContentDiffSpec,
    ContentRenderSpec, ContentSpec, DiffSpec, FileViewSpec, GroupChildPart, GutterSpec, HboxItem,
    ImageSpec, LineSpec, LuaLeaf, MarkdownSpec, PanelSpec, RefreshSpec, RowPrefixSpec, RunsSpec,
    SeparatorSpec, TextSpec,
};
use smelt_transcript::transcript_content::ContentId;

#[derive(Clone)]
pub struct LuaBlockLayout(pub BlockLayout);

impl mlua::UserData for LuaBlockLayout {}

impl FromLua for LuaBlockLayout {
    fn from_lua(value: mlua::Value, _: &Lua) -> LuaResult<Self> {
        match &value {
            mlua::Value::UserData(ud) if ud.is::<Self>() => Ok(ud.borrow::<Self>()?.clone()),
            other => Err(mlua::Error::external(format!(
                "expected smelt.layout.Node, got {}",
                other.type_name()
            ))),
        }
    }
}

/// Column of an hbox. The node is the first positional element.
struct HboxColumn(HboxItem);

impl crate::lua::lua_type::LuaType for HboxColumn {
    fn lua_type() -> String {
        use crate::lua::lua_type::{LuaClassDecl, LuaClassField};
        let field = |name, ty: &str, optional, doc| LuaClassField {
            name,
            ty: ty.into(),
            optional,
            doc,
        };
        crate::lua::doc::record_class(LuaClassDecl {
            name: "smelt.layout.Column",
            doc: "One column of `smelt.layout.hbox`. Set at most one of `cols`, `fit` and `weight`.",
            visibility: crate::lua::doc::ApiVisibility::Public,
            fields: vec![
                field("[1]", "smelt.layout.Node", false, "Content of the column."),
                field("cols", "integer", true, "Fixed width in cells."),
                field("fit", "boolean", true, "Use the unwrapped content width when it is known, capped by the parent."),
                field("weight", "integer", true, "Share of the width left by fixed and fit columns. Defaults to 1."),
                field("copy_owner", "boolean", true, "This column owns the row's copy text. Defaults to the first column; at most one may set it."),
            ],
        });
        format!("{}|smelt.layout.Column", LuaBlockLayout::lua_type())
    }
}

impl FromLua for HboxColumn {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let mlua::Value::Table(table) = value else {
            return Ok(Self(HboxItem {
                constraint: Constraint::Fill(1),
                layout: LuaBlockLayout::from_lua(value, lua)?.0,
                copy_owner: false,
            }));
        };
        const CONTEXT: &str = "smelt.layout.Column";
        let mut opts = crate::lua::options::LuaOptions::new(table.clone(), CONTEXT);
        let cols = opts.get::<Option<u16>>("cols")?;
        let fit = opts.boolean("fit")?.unwrap_or(false);
        let weight = opts.get::<Option<u16>>("weight")?;
        let copy_owner = opts.boolean("copy_owner")?.unwrap_or(false);
        opts.finish_after(1)?;
        let constraint = match (cols, fit, weight) {
            (Some(cols), false, None) => Constraint::Length(cols),
            (None, true, None) => Constraint::Fit,
            (None, false, weight) => Constraint::Fill(weight.unwrap_or(1)),
            _ => {
                return Err(mlua::Error::external(format!(
                    "{CONTEXT}: set at most one of cols, fit and weight"
                )))
            }
        };
        Ok(Self(HboxItem {
            constraint,
            layout: crate::lua::options::field::<LuaBlockLayout, _>(&table, 1, CONTEXT)?.0,
            copy_owner,
        }))
    }
}

fn hbox_items(columns: Vec<HboxColumn>) -> LuaResult<Vec<HboxItem>> {
    let mut out: Vec<HboxItem> = columns.into_iter().map(|column| column.0).collect();
    match out.iter().filter(|item| item.copy_owner).count() {
        0 => {
            if let Some(first) = out.first_mut() {
                first.copy_owner = true;
            }
        }
        1 => {}
        _ => {
            return Err(mlua::Error::external(
                "smelt.layout.hbox: only one item may set copy_owner=true",
            ))
        }
    }
    Ok(out)
}

/// Options of `smelt.layout.text`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.TextOpts")]
struct TextOpts {
    /// Text style; dimmed without it.
    style: Option<LuaSpanStyle>,
    /// Parse ANSI escapes in the text.
    ansi: Option<bool>,
}

/// How `smelt.layout.content` renders its text.
#[derive(Clone, Copy, Default, LuaAlias)]
#[lua(name = "smelt.layout.ContentFormat")]
enum ContentFormat {
    #[default]
    Text,
    Markdown,
    Code,
    File,
}

/// Options of `smelt.layout.content`. Each format takes only its own options.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.ContentOpts")]
struct ContentOpts {
    /// Defaults to `text`.
    format: Option<ContentFormat>,
    /// `text`: text style; dimmed without it.
    style: Option<LuaSpanStyle>,
    /// `text`: parse ANSI escapes.
    ansi: Option<bool>,
    /// `markdown`: dim all spans.
    dim: Option<bool>,
    /// `markdown`: italicize inline spans.
    italic: Option<bool>,
    /// `markdown`: format inline Markdown line by line without block parsing.
    inline: Option<bool>,
    /// `code` and `file`: language name.
    lang: Option<String>,
    /// `file`: path that picks the syntax without `lang`.
    path: Option<String>,
}

impl ContentOpts {
    fn render(self) -> LuaResult<ContentRenderSpec> {
        let format = self.format.unwrap_or_default();
        let given = [
            (
                "style",
                self.style.is_some(),
                matches!(format, ContentFormat::Text),
            ),
            (
                "ansi",
                self.ansi.is_some(),
                matches!(format, ContentFormat::Text),
            ),
            (
                "dim",
                self.dim.is_some(),
                matches!(format, ContentFormat::Markdown),
            ),
            (
                "italic",
                self.italic.is_some(),
                matches!(format, ContentFormat::Markdown),
            ),
            (
                "inline",
                self.inline.is_some(),
                matches!(format, ContentFormat::Markdown),
            ),
            (
                "lang",
                self.lang.is_some(),
                matches!(format, ContentFormat::Code | ContentFormat::File),
            ),
            (
                "path",
                self.path.is_some(),
                matches!(format, ContentFormat::File),
            ),
        ];
        if let Some((key, ..)) = given.iter().find(|(_, set, allowed)| *set && !allowed) {
            return Err(mlua::Error::external(format!(
                "smelt.layout.ContentOpts: `{key}` does not apply to this format"
            )));
        }
        Ok(match format {
            ContentFormat::Text => ContentRenderSpec::Text {
                style: self.style.unwrap_or_default().0,
                ansi: self.ansi.unwrap_or(false),
            },
            ContentFormat::Markdown => ContentRenderSpec::Markdown {
                dim: self.dim.unwrap_or(false),
                italic: self.italic.unwrap_or(false),
                inline: self.inline.unwrap_or(false),
            },
            ContentFormat::Code => ContentRenderSpec::Code {
                lang: self.lang.unwrap_or_default(),
                cache: Default::default(),
            },
            ContentFormat::File => ContentRenderSpec::File {
                path: self.path.unwrap_or_default(),
                lang: self.lang,
                cache: Default::default(),
            },
        })
    }
}

/// Options of `smelt.layout.content_diff`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.ContentDiffOpts")]
struct ContentDiffOpts {
    /// Content id of the edited source fragment.
    anchor_content_id: Option<u64>,
    /// Path that picks the syntax without `lang`.
    path: Option<String>,
    /// Language name.
    lang: Option<String>,
    /// Both contents are complete files. Defaults to false.
    full_file: Option<bool>,
}

/// Part of each tool that `smelt.layout.group_children` shows.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.layout.GroupPart")]
enum GroupPart {
    ToolHeader,
}

/// Options of `smelt.layout.group_children`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.GroupChildrenOpts")]
struct GroupChildrenOpts {
    /// Show only this part of each tool, without gaps, and skip other children.
    part: Option<GroupPart>,
}

/// Options of `smelt.layout.runs`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.RunsOpts")]
struct RunsOpts {
    /// Style under every span; span styles stack on top.
    style: Option<LuaSpanStyle>,
    /// Indent of soft-wrapped rows in cells. Defaults to 0.
    continuation_indent: Option<u16>,
    /// Show at most this many rows; the last one ends with `…` when the text needs more.
    max_rows: Option<u16>,
    /// Spans after the text that the cut never hides.
    #[lua(default)]
    tail: LuaStyledLine,
    /// Spans after the tail. A field stays together if it fits on a fresh row; wider fields wrap at spaces.
    #[lua(default)]
    note: LuaStyledLine,
}

/// Options of `smelt.layout.line`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.LineOpts")]
struct LineOpts {
    /// Style under every span; span styles stack on top.
    style: Option<LuaSpanStyle>,
}

/// Options of `smelt.layout.markdown`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.MarkdownOpts")]
struct MarkdownOpts {
    /// Dim all spans.
    dim: Option<bool>,
    /// Italicize inline spans.
    italic: Option<bool>,
    /// Format inline Markdown line by line without block parsing.
    inline: Option<bool>,
}

/// Options of `smelt.layout.code`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.CodeOpts")]
struct CodeOpts {
    /// Language name.
    lang: Option<String>,
}

/// Options of `smelt.layout.refresh`.
#[derive(LuaOpts)]
#[lua(name = "smelt.layout.RefreshOpts")]
struct RefreshOpts {
    /// Delay in milliseconds before the containing transcript node renders again. Must be positive.
    after_ms: u64,
}

/// Options of `smelt.layout.separator`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.SeparatorOpts")]
struct SeparatorOpts {
    /// Text centered in the row.
    #[lua(default)]
    label: LuaStyledLine,
    /// Style of the fill and the label. Defaults to `{ dim = true }`.
    style: Option<LuaSpanStyle>,
    /// Make the row selectable and searchable. Defaults to false.
    selectable: Option<bool>,
}

/// Options of `smelt.layout.panel`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.PanelOpts")]
struct PanelOpts {
    /// Panel style. The fill takes the background of `bg`, else of `hl_group`, else of `Normal`.
    style: Option<LuaSpanStyle>,
    /// Inner padding in cells and rows. Defaults to 1.
    padding: Option<u16>,
}

/// Options of `smelt.layout.diff`.
#[derive(LuaOpts)]
#[lua(name = "smelt.layout.DiffOpts")]
struct DiffOpts {
    /// Text before the change. Defaults to empty.
    #[lua(default)]
    old: String,
    /// Text after the change. Defaults to empty.
    #[lua(default)]
    new: String,
    /// Path that picks the syntax without `lang`.
    #[lua(default)]
    path: String,
    /// Text that anchors the diff in the file. Defaults to `old`.
    anchor: Option<String>,
    /// Language name.
    lang: Option<String>,
    /// `old` is the complete file before the edit, so the preview stays the same after the write.
    full_file: Option<bool>,
}

/// Options of `smelt.layout.file_view`.
#[derive(LuaOpts)]
#[lua(name = "smelt.layout.FileViewOpts")]
struct FileViewOpts {
    /// Path that picks the syntax without `lang`.
    #[lua(default)]
    path: String,
    /// Source text. Defaults to empty.
    #[lua(default)]
    content: String,
    /// Language name.
    lang: Option<String>,
}

/// Options of `smelt.layout.image`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.ImageOpts")]
struct ImageOpts {
    /// Text shown when the snapshot cannot be decoded. Defaults to `[image]`.
    label: Option<String>,
    /// Text that copying the image yields.
    #[lua(default)]
    source: String,
    /// Fit the image to this many rows.
    max_rows: Option<u16>,
}

/// Options of `smelt.layout.gutter`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.layout.GutterOpts")]
struct GutterOpts {
    /// Prefix of each row. Defaults to two spaces.
    text: Option<String>,
    /// Let row styles include the prefix. Defaults to false.
    styled: Option<bool>,
}

/// Options of `smelt.layout.row_prefix`.
#[derive(LuaOpts)]
#[lua(name = "smelt.layout.RowPrefixOpts")]
struct RowPrefixOpts {
    /// Prefix of the first row.
    #[lua(default)]
    first: LuaStyledLine,
    /// Prefix of every later row. Defaults to `first`.
    rest: Option<LuaStyledLine>,
}

/// Rows that `smelt.layout.cap` keeps.
#[derive(Clone, Copy, Default, LuaAlias)]
#[lua(name = "smelt.layout.CapKeep")]
enum CapEnd {
    #[default]
    Head,
    Tail,
    HeadTail,
}

/// Where `smelt.layout.cap` says how many rows it hides.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.layout.CapMarker")]
enum CapMarkerPlace {
    Above,
    Below,
    Middle,
}

/// Options of `smelt.layout.cap`.
#[derive(LuaOpts)]
#[lua(name = "smelt.layout.CapOpts")]
struct CapOpts {
    /// Rows to show. Defaults to 20.
    rows: Option<u16>,
    /// Defaults to `head`.
    keep: Option<CapEnd>,
    /// `above` or `below` for `head` and `tail`, which then show one extra row rather than a marker that would hide it; `middle` for `head_tail`.
    marker: Option<CapMarkerPlace>,
    /// Rows kept at the start for `head_tail`. Defaults to 1.
    head_rows: Option<u16>,
    /// Full row count of the source, for the marker of a `tail` cap.
    total_rows: Option<u64>,
}

impl CapOpts {
    fn keep(&self) -> LuaResult<CapKeep> {
        let edge = || match self.marker {
            None => Ok(None),
            Some(CapMarkerPlace::Above) => Ok(Some(CapMarker::Above)),
            Some(CapMarkerPlace::Below) => Ok(Some(CapMarker::Below)),
            Some(CapMarkerPlace::Middle) => Err(mlua::Error::external(
                "smelt.layout.cap: marker `middle` needs keep = \"head_tail\"",
            )),
        };
        Ok(match self.keep.unwrap_or_default() {
            CapEnd::Head => CapKeep::Head { marker: edge()? },
            CapEnd::Tail => CapKeep::Tail { marker: edge()? },
            CapEnd::HeadTail => CapKeep::HeadTail {
                head: self.head_rows.unwrap_or(1),
                marker: match self.marker {
                    None => false,
                    Some(CapMarkerPlace::Middle) => true,
                    Some(_) => {
                        return Err(mlua::Error::external(
                            "smelt.layout.cap: keep = \"head_tail\" only takes marker `middle`",
                        ))
                    }
                },
            },
        })
    }
}

fn leaf(leaf: LuaLeaf) -> LuaBlockLayout {
    LuaBlockLayout(BlockLayout::Leaf(leaf))
}

fn content_id(id: u64) -> ContentId {
    ContentId::new(id)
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
        "Plain text. Wrapping is computed by the transcript at the current width.",
        &["content", "opts"],
        |_, (content, opts): (String, Option<TextOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(leaf(LuaLeaf::Text(TextSpec {
                content,
                style: opts.style.unwrap_or_default().0,
                ansi: opts.ansi.unwrap_or(false),
            })))
        },
    )?;
    m.fn_(
        "content",
        "Transcript content by id. `content_id` comes from renderer metadata and is resolved by Rust without exposing the complete payload to Lua.",
        &["content_id", "opts"],
        |_, (id, opts): (u64, Option<ContentOpts>)| -> LuaResult<LuaBlockLayout> {
            Ok(leaf(LuaLeaf::Content(ContentSpec {
                id: content_id(id),
                render: opts.unwrap_or_default().render()?,
            })))
        },
    )?;
    m.fn_(
        "content_diff",
        "Diff of two transcript contents. `old_content_id` and `new_content_id` come from renderer metadata and are resolved by Rust without exposing source payloads to Lua.",
        &["old_content_id", "new_content_id", "opts"],
        |_, (old, new, opts): (u64, u64, Option<ContentDiffOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(leaf(LuaLeaf::ContentDiff(ContentDiffSpec {
                old_id: content_id(old),
                new_id: content_id(new),
                anchor_id: opts.anchor_content_id.map(content_id),
                path: opts.path.unwrap_or_default(),
                lang: opts.lang,
                full_file: opts.full_file.unwrap_or(false),
            })))
        },
    )?;
    m.fn_(
        "group_children",
        "Children of an expanded transcript group.",
        &["opts"],
        |_, opts: Option<GroupChildrenOpts>| -> LuaResult<LuaBlockLayout> {
            Ok(leaf(LuaLeaf::GroupChildren(
                match opts.unwrap_or_default().part {
                    None => GroupChildPart::Full,
                    Some(GroupPart::ToolHeader) => GroupChildPart::ToolHeader,
                },
            )))
        },
    )?;
    m.fn_(
        "runs",
        "Styled text that wraps. `lines` is a string or a list of lines, each a string or a list of `smelt.Span`.",
        &["lines", "opts"],
        |_, (lines, opts): (LuaStyledLines, Option<RunsOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            if opts.max_rows == Some(0) {
                return Err(mlua::Error::external(
                    "smelt.layout.runs: `max_rows` must be positive",
                ));
            }
            Ok(leaf(LuaLeaf::Runs(RunsSpec {
                lines: lines.0,
                style: opts.style.unwrap_or_default().0,
                continuation_indent: opts.continuation_indent.unwrap_or(0),
                max_rows: opts.max_rows,
                tail: opts.tail.0,
                note: opts.note.0,
                syntax_highlights: Default::default(),
            })))
        },
    )?;
    m.fn_(
        "line",
        "One styled line that does not wrap; see `runs` for text that does. A nonempty span list whose spans are all `selectable = false` is decorative: copying skips the row and its newline unless layout composition adds selectable cells or source text.",
        &["spans", "opts"],
        |_, (spans, opts): (LuaStyledLine, Option<LineOpts>)| -> LuaResult<LuaBlockLayout> {
            Ok(leaf(LuaLeaf::Line(LineSpec {
                spans: spans.0,
                style: opts.unwrap_or_default().style.unwrap_or_default().0,
                syntax_highlights: Default::default(),
            })))
        },
    )?;
    m.fn_(
        "markdown",
        "Rendered Markdown.",
        &["content", "opts"],
        |_, (content, opts): (String, Option<MarkdownOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(leaf(LuaLeaf::Markdown(MarkdownSpec {
                content,
                dim: opts.dim.unwrap_or(false),
                italic: opts.italic.unwrap_or(false),
                inline: opts.inline.unwrap_or(false),
            })))
        },
    )?;
    m.fn_(
        "code",
        "Syntax-highlighted code.",
        &["content", "opts"],
        |_, (content, opts): (String, Option<CodeOpts>)| -> LuaResult<LuaBlockLayout> {
            Ok(leaf(LuaLeaf::Code(CodeSpec {
                content,
                lang: opts.unwrap_or_default().lang.unwrap_or_default(),
            })))
        },
    )?;
    m.fn_(
        "refresh",
        "Return `child` unchanged while requesting that its containing top-level transcript node be rendered again after a delay. The delay is cache metadata and does not affect measurement, rendering, or selection.",
        &["child", "opts"],
        |_, (child, opts): (LuaBlockLayout, RefreshOpts)| -> LuaResult<LuaBlockLayout> {
            if opts.after_ms == 0 {
                return Err(mlua::Error::external(
                    "smelt.layout.refresh: opts.after_ms must be positive",
                ));
            }
            Ok(LuaBlockLayout(BlockLayout::Refresh {
                child: Box::new(child.0),
                spec: RefreshSpec {
                    after_ms: opts.after_ms,
                },
            }))
        },
    )?;
    m.fn_(
        "separator",
        "Full-width horizontal rule with an optional label.",
        &["opts"],
        |_, opts: Option<SeparatorOpts>| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(leaf(LuaLeaf::Separator(SeparatorSpec {
                label: opts.label.0,
                style: opts.style.map_or_else(
                    || SpanStyle {
                        dim: true,
                        ..SpanStyle::default()
                    },
                    |style| style.0,
                ),
                selectable: opts.selectable.unwrap_or(false),
            })))
        },
    )?;
    m.fn_(
        "panel",
        "Render `child` inside a full-width background panel.",
        &["child", "opts"],
        |_, (child, opts): (LuaBlockLayout, Option<PanelOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(LuaBlockLayout(BlockLayout::Panel {
                child: Box::new(child.0),
                spec: PanelSpec {
                    style: opts.style.unwrap_or_default().0,
                    padding: opts.padding.unwrap_or(1),
                },
            }))
        },
    )?;
    m.fn_(
        "style",
        "Apply an inherited style to a child layout. Child spans stack their own styles on top.",
        &["child", "style"],
        |_, (child, style): (LuaBlockLayout, LuaSpanStyle)| -> LuaResult<LuaBlockLayout> {
            Ok(LuaBlockLayout(BlockLayout::Style {
                child: Box::new(child.0),
                spec: style.0,
            }))
        },
    )?;
    let diff_context = std::sync::Arc::clone(shared);
    m.fn_(
        "diff",
        "Inline diff of two texts.",
        &["opts"],
        move |_, opts: DiffOpts| -> LuaResult<LuaBlockLayout> {
            let full_file = opts.full_file.unwrap_or(false);
            let base = if full_file {
                opts.old.clone()
            } else {
                std::fs::read_to_string(diff_context.resolve_project_path(&opts.path))
                    .unwrap_or_default()
            };
            Ok(leaf(LuaLeaf::Diff(DiffSpec {
                anchor: opts.anchor.unwrap_or_else(|| opts.old.clone()),
                old: opts.old,
                new: opts.new,
                path: opts.path,
                lang: opts.lang,
                full_file,
                base,
            })))
        },
    )?;
    m.fn_(
        "file_view",
        "Syntax-highlighted file with a line-number column.",
        &["opts"],
        |_, opts: FileViewOpts| -> LuaResult<LuaBlockLayout> {
            Ok(leaf(LuaLeaf::FileView(FileViewSpec {
                content: opts.content,
                path: opts.path,
                lang: opts.lang,
            })))
        },
    )?;
    m.fn_(
        "image",
        "Image from `smelt.image.display_snapshot`, returned as a tool `display_content` field and passed by its `content_id`. The snapshot is fitted to the available width; it shows as full-resolution Kitty graphics when the terminal supports them and colored half-blocks otherwise.",
        &["content_id", "opts"],
        |_, (id, opts): (u64, Option<ImageOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(leaf(LuaLeaf::Image(ImageSpec {
                id: content_id(id),
                label: opts.label.unwrap_or_else(|| "[image]".into()),
                source: opts.source,
                max_rows: opts.max_rows,
            })))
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
        "Render `child` with a non-selectable prefix on each row. The prefix takes its width before the child wraps.",
        &["child", "opts"],
        |_, (child, opts): (LuaBlockLayout, Option<GutterOpts>)| -> LuaResult<LuaBlockLayout> {
            let opts = opts.unwrap_or_default();
            Ok(LuaBlockLayout(BlockLayout::Gutter {
                child: Box::new(child.0),
                spec: GutterSpec {
                    text: opts.text.unwrap_or_else(|| "  ".to_string()),
                    styled: opts.styled.unwrap_or(false),
                },
            }))
        },
    )?;
    m.fn_(
        "row_prefix",
        "Prefix the rows of `child` after it has produced them. Prefix spans keep their own `selectable` flags: set `selectable = false` for pure chrome, leave it true for copyable labels. The widest prefix takes its width before the child wraps, so prefixed rows stay within the layout width. Put this outside `layout.cap` when cap markers should inherit the same row chrome.",
        &["child", "opts"],
        |_, (child, opts): (LuaBlockLayout, RowPrefixOpts)| -> LuaResult<LuaBlockLayout> {
            let first = opts.first.0;
            let rest = opts.rest.map_or_else(|| first.clone(), |rest| rest.0);
            Ok(LuaBlockLayout(BlockLayout::RowPrefix {
                child: Box::new(child.0),
                spec: RowPrefixSpec { first, rest },
            }))
        },
    )?;
    m.fn_(
        "cap",
        "Cap a child by rendered rows.",
        &["child", "opts"],
        |_, (child, opts): (LuaBlockLayout, CapOpts)| -> LuaResult<LuaBlockLayout> {
            Ok(LuaBlockLayout(BlockLayout::Cap {
                child: Box::new(child.0),
                spec: CapSpec {
                    rows: opts.rows.unwrap_or(20),
                    keep: opts.keep()?,
                    total_rows: opts.total_rows,
                },
            }))
        },
    )?;
    m.fn_(
        "vbox",
        "Stack nodes vertically.",
        &["items"],
        |_, items: Vec<LuaBlockLayout>| -> LuaResult<LuaBlockLayout> {
            Ok(LuaBlockLayout(BlockLayout::Vbox(
                items.into_iter().map(|item| item.0).collect(),
            )))
        },
    )?;
    m.fn_(
        "hbox",
        "Lay nodes out side by side. An item is a node, which shares the remaining width, or a `smelt.layout.Column`. Fixed and fit columns take their width first.",
        &["items"],
        |_, items: Vec<HboxColumn>| -> LuaResult<LuaBlockLayout> {
            Ok(LuaBlockLayout(BlockLayout::Hbox(hbox_items(items)?)))
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns(copy_owners: &[Option<bool>]) -> LuaResult<Vec<HboxItem>> {
        let lua = Lua::new();
        hbox_items(
            copy_owners
                .iter()
                .map(|copy_owner| {
                    let entry = lua.create_table()?;
                    entry.set(1, LuaBlockLayout(BlockLayout::Empty))?;
                    entry.set("copy_owner", *copy_owner)?;
                    HboxColumn::from_lua(mlua::Value::Table(entry), &lua)
                })
                .collect::<LuaResult<_>>()?,
        )
    }

    fn owners(items: Vec<HboxItem>) -> Vec<bool> {
        items.into_iter().map(|item| item.copy_owner).collect()
    }

    #[test]
    fn hbox_defaults_copy_owner_to_first_item() {
        assert_eq!(owners(columns(&[None, None]).unwrap()), [true, false]);
    }

    #[test]
    fn hbox_accepts_one_explicit_copy_owner() {
        let items = columns(&[Some(false), Some(true)]).unwrap();
        assert_eq!(owners(items), [false, true]);
    }

    #[test]
    fn hbox_rejects_multiple_copy_owners() {
        let error = columns(&[Some(true), Some(true)]).unwrap_err();
        assert!(error.to_string().contains("only one item"));
    }
}
