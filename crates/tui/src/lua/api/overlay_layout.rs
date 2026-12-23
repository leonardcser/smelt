//! Layout-tree nodes built by the `smelt.ui` constructors and consumed by the
//! main layout composer, overlays, dialogs and decorations.
//!
//! Constraint vocabulary on item slots matches `Constraint`:
//! integer (cells), `"fit"`, `"fill"`, `"grow"`, `"N%"` (shorthand for `"pct:N"`),
//! `"min:N"`, `"max:N"`, `"pct:N"`, `"ratio:N/M"`, or the long table form
//! `{ kind = "...", n = N }`.

use crate::lua::parse::{LuaBorder, LuaConstraint, LuaStyle, LuaTitle};
use crate::smelt_edit::layout::{
    Axis, Border, DividerStyles, Justify, Split, SplitOptions, SplitPane, SplitResizeMode,
    SplitSize,
};
use crate::smelt_edit::{Constraint, Natural, NaturalRef, StaticNatural};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::options::{field, LuaOptions};
use std::sync::{Arc, Mutex};

/// Never call Lua while the host or the callback registry is borrowed.
pub(crate) fn release_layout(lua: &Lua, handle: crate::smelt_edit::LuaHandle) -> LuaResult<()> {
    let shared = super::current_shared(lua)?;
    let cleanup = shared
        .callbacks
        .lock()
        .map_err(|_| LuaError::external("callback registry poisoned"))?
        .remove(&handle.0);
    if let Some(cleanup) = cleanup {
        lua.registry_value::<mlua::Function>(&cleanup.key)?
            .call::<()>(())?;
    }
    Ok(())
}

pub(super) fn mount_layout(
    lua: &Lua,
    owner: crate::smelt_edit::ScopeOwner,
    cleanup: Option<mlua::Function>,
) -> LuaResult<()> {
    let previous = crate::lua::with_app(|app| -> LuaResult<_> {
        let handle = if let Some(cleanup) = cleanup {
            let shared = super::current_shared(lua)?;
            Some(crate::smelt_edit::LuaHandle(
                crate::lua::register_callback_handle(&shared, lua, cleanup)?,
            ))
        } else {
            None
        };
        Ok(app.ui.replace_layout_cleanup(owner, handle))
    })??;
    if let Some(old) = previous {
        release_layout(lua, old)?;
    }
    Ok(())
}

/// Mutable cell shared between Lua (`sizer:set_size(w, h)`) and the
/// term layout resolver (`Natural::size`). Lock contention is negligible -
/// the cell is only read during layout passes and written from Lua key
/// handlers / state changes.
#[derive(Clone)]
pub struct LuaSizer {
    pub(crate) inner: Arc<Mutex<(u16, u16)>>,
}

impl LuaSizer {
    fn new(w: u16, h: u16) -> Self {
        Self {
            inner: Arc::new(Mutex::new((w, h))),
        }
    }
}

impl mlua::UserData for LuaSizer {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("set_size", |_, this, (w, h): (u16, u16)| {
            if let Ok(mut cell) = this.inner.lock() {
                *cell = (w, h);
            }
            Ok(())
        });
        methods.add_method("size", |_, this, ()| {
            let (w, h) = this.inner.lock().map(|c| *c).unwrap_or((0, 0));
            Ok((w, h))
        });
    }
}

impl LuaType for LuaSizer {
    fn lua_type() -> String {
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: "smelt.ui.Sizer",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.ui.Sizer"),
            doc: "Shareable natural-size handle returned by `smelt.ui.sizer`.",
            fields: vec![
                LuaClassField {
                    name: "size",
                    ty: "fun(self: smelt.ui.Sizer): integer, integer".into(),
                    optional: false,
                    doc: "Return the current natural width and height.",
                },
                LuaClassField {
                    name: "set_size",
                    ty: "fun(self: smelt.ui.Sizer, w: integer, h: integer)".into(),
                    optional: false,
                    doc: "Set the natural size. Leaves using this sizer resize on the next frame.",
                },
            ],
        });
        "smelt.ui.Sizer".into()
    }
}

/// `Natural` impl that reads from the shared `LuaSizer` cell each frame.
struct LuaSizerNatural(Arc<Mutex<(u16, u16)>>);

impl Natural for LuaSizerNatural {
    fn size(&self, _cap: (u16, u16)) -> (u16, u16) {
        self.0.lock().map(|c| *c).unwrap_or((0, 0))
    }
}

/// A layout node built in Lua and resolved by the host for root layouts,
/// dialogs, overlays, and decorations.
#[derive(Clone)]
pub(crate) enum LayoutNode {
    /// Expanded at mount, before borrowing the host to validate the tree.
    Slot(String, Option<mlua::Table>),
    /// Required docked surface. Its siblings are chosen by the screen composer.
    DialogStage { id: crate::smelt_edit::ContainerId },
    /// A window/paint id leaf. Resolution to `WinId` vs `PaintId` happens at
    /// `overlay.open` time via `resolve_leaf_id`.
    Leaf {
        raw_id: u64,
        natural: Option<NaturalRef>,
    },
    /// Vertical or horizontal container. Children are laid out along the
    /// primary axis with their `constraint`; the cross axis fills the
    /// container's extent.
    Container {
        kind: ContainerKind,
        items: Vec<LayoutItem>,
        gap: u16,
        justify: Justify,
    },
    /// Border, title and padding around one subtree.
    Frame {
        child: Box<LayoutNode>,
        chrome: FrameChrome,
    },
    Split {
        split: Split,
        children: Box<[LayoutNode; 2]>,
    },
}

impl LayoutNode {
    pub(crate) fn nodes(&self) -> impl Iterator<Item = &Self> {
        let mut stack = vec![self];
        std::iter::from_fn(move || {
            let node = stack.pop()?;
            match node {
                Self::Frame { child, .. } => stack.push(child),
                Self::Split { children, .. } => stack.extend(children.iter().rev()),
                Self::Container { items, .. } => {
                    stack.extend(items.iter().rev().map(|item| &item.node));
                }
                Self::DialogStage { .. } | Self::Leaf { .. } | Self::Slot(..) => {}
            }
            Some(node)
        })
    }

    /// Omit empty slots rather than leaving their constraints and gaps behind.
    fn expand(&mut self, resolve: &mlua::Function) -> LuaResult<bool> {
        match self {
            Self::Slot(name, opts) => {
                let Some(node) =
                    resolve.call::<Option<LuaUiLayout>>((name.as_str(), opts.clone()))?
                else {
                    return Ok(false);
                };
                *self = node.0;
            }
            Self::Container { items, .. } => {
                let mut keep = 0;
                for i in 0..items.len() {
                    if items[i].node.expand(resolve)? {
                        items.swap(i, keep);
                        keep += 1;
                    }
                }
                if keep == 0 && !items.is_empty() {
                    return Ok(false);
                }
                items.truncate(keep);
            }
            Self::Frame { child, .. } => return child.expand(resolve),
            Self::Split { children, .. } => {
                let first = children[0].expand(resolve)?;
                let second = children[1].expand(resolve)?;
                match (first, second) {
                    (false, false) => return Ok(false),
                    (true, false) => *self = children[0].clone(),
                    (false, true) => *self = children[1].clone(),
                    _ => {}
                }
            }
            Self::Leaf { .. } | Self::DialogStage { .. } => {}
        }
        Ok(true)
    }

    pub(crate) fn validate_screen(
        &self,
        dialog: Option<crate::smelt_edit::ContainerId>,
    ) -> Result<(), String> {
        let mut regions = std::collections::HashSet::new();
        let mut required = dialog;
        for node in self.nodes() {
            match node {
                Self::Frame { chrome, .. } => {
                    if let Some(name) = &chrome.region {
                        if !regions.insert(name) {
                            return Err(format!("screen region '{name}' may only be mounted once"));
                        }
                    }
                }
                Self::DialogStage { id } if required.take() != Some(*id) => {
                    return Err("screen composer included a stale or duplicate dialog stage".into());
                }
                _ => {}
            }
        }
        if required.is_some() {
            return Err("screen composer omitted the active dialog stage".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ContainerKind {
    Vbox,
    Hbox,
}

#[derive(Clone, Default)]
pub(crate) struct FrameChrome {
    pub region: Option<Arc<str>>,
    pub border: Option<Border>,
    pub title: Option<crate::smelt_edit::layout::Title>,
    pub padding: u16,
}

/// One slot inside a `Container`. `constraint` sizes the slot along the
/// container's primary axis; the inner `node` fills the slot.
#[derive(Clone)]
pub(crate) struct LayoutItem {
    pub constraint: Constraint,
    pub node: LayoutNode,
}

/// Lua userdata wrapper for a built layout subtree.
#[derive(Clone)]
pub struct LuaUiLayout(pub(crate) LayoutNode);

impl mlua::UserData for LuaUiLayout {}

pub struct LuaLeaf(crate::lua::paint::LeafKind);

impl LuaType for LuaLeaf {
    fn lua_type() -> String {
        "(smelt.win.Win | smelt.paint.Paint)".into()
    }
}

impl IntoLua for LuaLeaf {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        match self.0 {
            crate::lua::paint::LeafKind::Window(id) => super::win::LuaWin { id }.into_lua(lua),
            crate::lua::paint::LeafKind::Paint(id) => {
                super::paint::LuaPaintReg { id }.into_lua(lua)
            }
        }
    }
}

impl FromLua for LuaUiLayout {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(mlua::AnyUserData::from_lua(value, lua)?
            .borrow::<Self>()?
            .clone())
    }
}

fn parse_split_size(value: mlua::Value) -> LuaResult<SplitSize> {
    let size = match value {
        mlua::Value::Nil => Some(SplitSize::default()),
        mlua::Value::Integer(n) => u16::try_from(n).ok().map(SplitSize::Cells),
        mlua::Value::String(text) => {
            let text = text.to_str()?;
            if let Some(ratio) = text.strip_prefix("ratio:") {
                ratio
                    .split_once('/')
                    .and_then(|(n, d)| SplitSize::ratio(n.parse().ok()?, d.parse().ok()?))
            } else {
                text.strip_suffix('%')
                    .or_else(|| text.strip_prefix("pct:"))
                    .and_then(|p| SplitSize::ratio(p.parse().ok()?, 100))
            }
        }
        _ => None,
    };
    size.ok_or_else(|| mlua::Error::external(
        "split size must be integer cells in 0..65535, a percentage in 0..100%, or ratio:N/M with 0 <= N <= M and M > 0",
    ))
}

/// Retained sizing is independent of the layout children built for each frame.
#[derive(Clone)]
pub struct LuaSplit(Split);

impl LuaSplit {
    fn layout(&self, first: LuaUiLayout, second: LuaUiLayout) -> LuaUiLayout {
        LuaUiLayout(LayoutNode::Split {
            split: self.0.clone(),
            children: Box::new([first.0, second.0]),
        })
    }
}

/// The `split:size()` form of a preference: integer cells or `ratio:N/M`.
pub(crate) fn split_size_json(size: SplitSize) -> serde_json::Value {
    match size {
        SplitSize::Cells(cells) => cells.into(),
        SplitSize::Ratio(ratio) => {
            format!("ratio:{}/{}", ratio.numerator(), ratio.denominator()).into()
        }
    }
}

fn split_changed(lua: &Lua, changed: bool) -> LuaResult<bool> {
    if changed {
        let shared = super::current_shared(lua)?;
        shared.request_layout_refresh();
    }
    Ok(changed)
}

impl mlua::UserData for LuaSplit {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method(
            "layout",
            |_, this, (first, second): (LuaUiLayout, LuaUiLayout)| Ok(this.layout(first, second)),
        );
        methods.add_method("size", |lua, this, ()| -> LuaResult<mlua::Value> {
            match split_size_json(this.0.preferred_size()) {
                serde_json::Value::String(text) => {
                    Ok(mlua::Value::String(lua.create_string(text)?))
                }
                size => Ok(mlua::Value::Integer(size.as_i64().unwrap_or_default())),
            }
        });
        methods.add_method("set_size", |lua, this, size: mlua::Value| {
            if size.is_nil() {
                return Err(LuaError::external("split size is required"));
            }
            split_changed(lua, this.0.set_preferred_size(parse_split_size(size)?))
        });
        methods.add_method("reset", |lua, this, ()| split_changed(lua, this.0.reset()));
        methods.add_method("resize", |lua, this, delta: i32| {
            let changed = crate::lua::with_app(|app| {
                app.ui
                    .resolved_split(this.0.id())
                    .is_some_and(|split| split.resize(this.0.options().pane, delta))
            })?;
            split_changed(lua, changed)
        });
        methods.add_method("equalize", |lua, this, ()| {
            let changed = crate::lua::with_app(|app| {
                app.ui
                    .resolved_split(this.0.id())
                    .is_some_and(|split| split.equalize())
            })?;
            split_changed(lua, changed)
        });
    }
}

impl LuaType for LuaSplit {
    fn lua_type() -> String {
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: "smelt.ui.Split",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.ui.Split"),
            doc: "Retained split handle. Compose new children with layout() without resetting user sizing. Identity, axis, minima, resize policy, and divider styles are immutable. Mount a handle only once at a time; persist size(), not the handle.",
            fields: vec![
                LuaClassField { name: "layout", ty: "fun(self: smelt.ui.Split, first: smelt.ui.Node, second: smelt.ui.Node): smelt.ui.Node".into(), optional: false, doc: "Compose two children with this handle. Rebuilding the children keeps the retained sizing. Wrap the result in smelt.ui.frame for a border, title or padding." },
                LuaClassField { name: "size", ty: "fun(self: smelt.ui.Split): integer | string".into(), optional: false, doc: "Unclamped preferred size: integer cells or ratio:N/M. Can be persisted and passed to set_size or the constructor." },
                LuaClassField { name: "set_size", ty: "fun(self: smelt.ui.Split, size: integer | string): boolean".into(), optional: false, doc: "Set or restore preferred sizing, without applying temporary screen bounds. Returns whether the preference changed." },
                LuaClassField { name: "reset", ty: "fun(self: smelt.ui.Split): boolean".into(), optional: false, doc: "Restore the initial preference. Returns whether it changed." },
                LuaClassField { name: "resize", ty: "fun(self: smelt.ui.Split, delta: integer): boolean".into(), optional: false, doc: "Grow the configured pane by signed cells using current mounted geometry and resize policy. Returns whether the preference changed; false when unmounted or at its bounds." },
                LuaClassField { name: "equalize", ty: "fun(self: smelt.ui.Split): boolean".into(), optional: false, doc: "Balance mounted panes using the configured resize policy. Returns whether the preference changed; false when unmounted." },
            ],
        });
        "smelt.ui.Split".into()
    }
}

/// Pane of a split.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.ui.SplitSide", mirror = "SplitPane")]
enum LuaSplitPane {
    First,
    Second,
}

/// How a split keeps a user's size when the terminal changes size.
#[derive(Clone, Copy, LuaAlias)]
#[lua(name = "smelt.ui.SplitResize", mirror = "SplitResizeMode")]
enum LuaSplitResize {
    Cells,
    Proportional,
}

/// Divider styles of a split.
#[derive(LuaOpts)]
#[lua(name = "smelt.ui.DividerOpts")]
struct DividerOpts {
    /// Style of the divider.
    normal: LuaStyle,
    /// Style while the divider is dragged. Defaults to the theme's `SmeltResizeHandle`.
    active: Option<LuaStyle>,
}

/// Size of a split pane.
struct LuaSplitSize(SplitSize);

impl LuaType for LuaSplitSize {
    fn lua_type() -> String {
        "integer|string".into()
    }
}

impl FromLua for LuaSplitSize {
    fn from_lua(value: mlua::Value, _: &Lua) -> LuaResult<Self> {
        parse_split_size(value).map(Self)
    }
}

/// Options for a two-pane resizable layout. Sizes include each child's frame. If the terminal cannot fit both minima, they shrink proportionally without discarding the preferred split.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.ui.SplitOpts")]
struct SplitOpts {
    /// Pane that `size`, persisted preferences and `split:resize` apply to. Defaults to `first`. Use `second` for a right or bottom panel.
    pane: Option<LuaSplitPane>,
    /// Initial size in cells, a percentage such as `30%`, or `ratio:N/M`. Defaults to `50%`.
    size: Option<LuaSplitSize>,
    /// Remember the size under this name. The split starts at the size the user last dragged it to, else `smelt.settings.splits[key]`, else `size`. Each resize is saved.
    key: Option<String>,
    /// Defaults to `proportional`; `cells` keeps a fixed width or height for the configured pane.
    resize: Option<LuaSplitResize>,
    /// Minimum first-pane size in cells. Defaults to 1.
    min_first: Option<u16>,
    /// Minimum second-pane size in cells. Defaults to 1.
    min_second: Option<u16>,
    /// Defaults to the theme's `SmeltSeparator` and `SmeltResizeHandle`.
    divider: Option<DividerOpts>,
}

fn create_split(lua: &Lua, axis: Axis, opts: SplitOpts) -> LuaResult<LuaSplit> {
    let size = match opts.size {
        Some(size) => size.0,
        None => parse_split_size(mlua::Value::Nil)?,
    };
    let styles = opts
        .divider
        .map(|styles| -> LuaResult<_> {
            let active = match styles.active {
                Some(active) => active,
                None => LuaStyle::from_lua("SmeltResizeHandle".into_lua(lua)?, lua)?,
            };
            Ok(DividerStyles {
                normal: styles.normal.resolve(),
                active: active.resolve(),
            })
        })
        .transpose()?;
    let options = SplitOptions {
        pane: opts.pane.map_or(SplitPane::First, Into::into),
        size,
        minimum: [opts.min_first.unwrap_or(1), opts.min_second.unwrap_or(1)],
        resize_mode: opts
            .resize
            .map_or(SplitResizeMode::Proportional, Into::into),
        styles,
    };
    Ok(LuaSplit(match opts.key {
        Some(key) => Split::keyed(axis, options, key),
        None => Split::new(axis, options),
    }))
}

impl LuaType for LuaUiLayout {
    fn lua_type() -> String {
        "smelt.ui.Node".into()
    }
}

/// Resolve a `smelt.ui.leaf(target)` argument to the raw u64 id
/// stored in the layout node. Accepts a `Win` userdata, a `Paint`
/// handle from `smelt.paint.new`, a raw paint id integer, or a
/// raw win id integer.
fn resolve_leaf_target(target: &mlua::Value) -> mlua::Result<u64> {
    match target {
        mlua::Value::UserData(ud) => {
            if let Ok(w) = ud.borrow::<super::win::LuaWin>() {
                return Ok(w.id.0);
            }
            if let Ok(p) = ud.borrow::<super::paint::LuaPaintReg>() {
                return Ok(p.id.0);
            }
            Err(mlua::Error::external(
                "smelt.ui.leaf: expected a Win or Paint handle (or raw id)",
            ))
        }
        mlua::Value::Integer(i) => Ok(*i as u64),
        mlua::Value::Number(n) => Ok(*n as u64),
        other => Err(mlua::Error::external(format!(
            "smelt.ui.leaf: expected Win/Paint handle or integer, got {}",
            other.type_name()
        ))),
    }
}

/// Natural size of a leaf: `{ w, h }`, or a `smelt.ui.sizer(...)` that can change.
struct LuaLeafSize(NaturalRef);

impl LuaType for LuaLeafSize {
    fn lua_type() -> String {
        format!("integer[]|{}", LuaSizer::lua_type())
    }
}

impl FromLua for LuaLeafSize {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(match value {
            mlua::Value::UserData(ud) => {
                let sizer = ud
                    .borrow::<LuaSizer>()
                    .map_err(|_| LuaError::external("expected { w, h } or a smelt.ui.Sizer"))?;
                Arc::new(LuaSizerNatural(sizer.inner.clone()))
            }
            value => {
                let [w, h] = <[u16; 2]>::from_lua(value, lua)
                    .map_err(|_| LuaError::external("expected { w, h } or a smelt.ui.Sizer"))?;
                Arc::new(StaticNatural(w, h))
            }
        }))
    }
}

/// Options of `smelt.ui.leaf`.
#[derive(LuaOpts)]
#[lua(name = "smelt.ui.LeafOpts")]
struct LeafOpts {
    /// Natural size of the leaf. Without it, windows report their content size and paints report none.
    size: Option<LuaLeafSize>,
}

/// Options of `smelt.ui.frame`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.ui.FrameOpts")]
struct FrameOpts {
    /// Border of the frame. Defaults to none.
    border: Option<LuaBorder>,
    /// Title in the border. A span with an `id` fires the framed window's `press` event with `title = id` when the frame directly wraps a leaf.
    title: Option<LuaTitle>,
    /// Inset in cells on all sides, inside any border. Defaults to 0.
    padding: Option<u16>,
}

/// How a box spreads surplus cells.
#[derive(Clone, Copy, Default, LuaAlias)]
#[lua(name = "smelt.ui.Justify")]
enum LuaJustify {
    #[default]
    Start,
    #[lua(rename = "space-between")]
    SpaceBetween,
}

/// Options of `smelt.ui.vbox` and `smelt.ui.hbox`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.ui.BoxOpts")]
struct BoxOpts {
    /// Minimum cells between children. Defaults to 0.
    gap: Option<u16>,
    /// `space-between` puts surplus cells into the gaps. Defaults to `start`.
    justify: Option<LuaJustify>,
}

/// A slot of a box: `{ node, width|height = <constraint> }`.
struct BoxItem<const VERTICAL: bool>(LayoutItem);

impl<const VERTICAL: bool> BoxItem<VERTICAL> {
    const AXIS: &'static str = if VERTICAL { "height" } else { "width" };
    const CLASS: &'static str = if VERTICAL {
        "smelt.ui.Row"
    } else {
        "smelt.ui.Column"
    };
}

impl<const VERTICAL: bool> LuaType for BoxItem<VERTICAL> {
    fn lua_type() -> String {
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: Self::CLASS,
            visibility: smelt_core::lua::doc::visibility_for_type(Self::CLASS),
            doc: "A slot of a box. The size is a number of cells, `N%`, `fit` (the child's natural size), `fill` (default), `grow` (`fit`, then share free space like `fill`), `min:N`, `max:N` or `ratio:N/M`.",
            fields: vec![
                LuaClassField { name: "[1]", ty: LuaUiLayout::lua_type(), optional: false, doc: "Child node." },
                LuaClassField { name: Self::AXIS, ty: LuaConstraint::lua_type(), optional: true, doc: "Size along the box." },
            ],
        });
        Self::CLASS.into()
    }
}

impl<const VERTICAL: bool> FromLua for BoxItem<VERTICAL> {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let table = mlua::Table::from_lua(value, lua)?;
        let node = field::<LuaUiLayout, _>(&table, 1, Self::CLASS)?.0;
        let mut opts = LuaOptions::new(table, Self::CLASS);
        let constraint = opts
            .get::<Option<LuaConstraint>>(Self::AXIS)?
            .map_or(Constraint::Fill, |constraint| constraint.0);
        opts.finish_after(1)?;
        Ok(Self(LayoutItem { constraint, node }))
    }
}

fn container<const VERTICAL: bool>(
    items: Vec<BoxItem<VERTICAL>>,
    opts: Option<BoxOpts>,
) -> LuaUiLayout {
    let opts = opts.unwrap_or_default();
    LuaUiLayout(LayoutNode::Container {
        kind: if VERTICAL {
            ContainerKind::Vbox
        } else {
            ContainerKind::Hbox
        },
        items: items.into_iter().map(|item| item.0).collect(),
        gap: opts.gap.unwrap_or(0),
        justify: match opts.justify.unwrap_or_default() {
            LuaJustify::Start => Justify::Start,
            LuaJustify::SpaceBetween => Justify::SpaceBetween,
        },
    })
}

/// Register the node constructors and helpers on the `smelt.ui` module.
pub(crate) fn register_layout_constructors(m: &LuaMod) -> LuaResult<()> {
    m.declaration_fn(
        "leaf",
        "Wrap a Win or Paint handle into a leaf node. Wrap the leaf in `smelt.ui.frame` for a border, title or padding.",
        &["win_or_paint", "opts"],
        |_, (target, opts): (mlua::Value, Option<LeafOpts>)| -> LuaResult<LuaUiLayout> {
            let raw_id = resolve_leaf_target(&target)?;
            let natural = opts.and_then(|opts| opts.size).map(|size| size.0);
            Ok(LuaUiLayout(LayoutNode::Leaf { raw_id, natural }))
        },
    )?;

    m.declaration_fn(
        "region",
        "Name a subtree of the screen layout for overlays. The region follows its outer bounds through resize and recomposition without changing its size. Each name may occur once in the mounted screen. The default layout marks `prompt` (input and its chrome, excluding the auxiliary row) and `workspace` (the area for pages and shell output).",
        &["name", "node"],
        |_, (name, node): (String, LuaUiLayout)| -> LuaResult<LuaUiLayout> {
            if name.is_empty() {
                return Err(LuaError::external("smelt.ui.region: expected a non-empty name"));
            }
            let chrome = FrameChrome { region: Some(name.into()), ..Default::default() };
            Ok(LuaUiLayout(LayoutNode::Frame { child: Box::new(node.0), chrome }))
        },
    )?;

    m.declaration_fn(
        "frame",
        "Wrap a subtree in a border, title and padding. Natural size is the child's demand plus the frame; the child fills the inset area when the parent grows. Frames nest.",
        &["node", "opts"],
        |_, (node, opts): (LuaUiLayout, Option<FrameOpts>)| -> LuaResult<LuaUiLayout> {
            let opts = opts.unwrap_or_default();
            let chrome = FrameChrome {
                region: None,
                border: opts.border.and_then(|border| border.0),
                title: opts.title.and_then(|title| title.0),
                padding: opts.padding.unwrap_or(0),
            };
            Ok(LuaUiLayout(LayoutNode::Frame { child: Box::new(node.0), chrome }))
        },
    )?;

    m.declaration_fn(
        "sizer",
        "Create a shareable natural-size handle for `smelt.ui.leaf(target, { size = sizer })`. The initial size is `(w, h)`, default `(0, 0)`. `sizer:set_size(w, h)` resizes every leaf using it on the next frame; `sizer:size()` returns the current size.",
        &["w", "h"],
        |_, (w, h): (Option<u16>, Option<u16>)| -> LuaResult<LuaSizer> {
            Ok(LuaSizer::new(w.unwrap_or(0), h.unwrap_or(0)))
        },
    )?;

    m.declaration_fn(
        "vbox",
        "Stack nodes top to bottom.",
        &["items", "opts"],
        |_, (items, opts): (Vec<BoxItem<true>>, Option<BoxOpts>)| -> LuaResult<LuaUiLayout> {
            Ok(container(items, opts))
        },
    )?;

    m.declaration_fn(
        "hbox",
        "Lay nodes out left to right.",
        &["items", "opts"],
        |_, (items, opts): (Vec<BoxItem<false>>, Option<BoxOpts>)| -> LuaResult<LuaUiLayout> {
            Ok(container(items, opts))
        },
    )?;

    m.private_declaration_fn("check_height", &["height"], |_, height: mlua::Value| {
        crate::lua::parse::constraint(Some(height), "smelt.ui.source.height")
            .map(|_| ())
            .map_err(LuaError::external)
    })?;
    m.private_declaration_fn(
        "slot_node",
        &["target", "opts"],
        |_, (target, opts): (String, Option<mlua::Table>)| {
            Ok(LuaUiLayout(LayoutNode::Slot(target, opts)))
        },
    )?;
    m.private_declaration_fn(
        "expand",
        &["node", "resolve"],
        |lua, (node, resolve): (mlua::Value, mlua::Function)| {
            let mut layout = {
                let tree = node
                    .as_userdata()
                    .ok_or_else(|| LuaError::external("expected a UI node"))?
                    .borrow::<LuaUiLayout>()?;
                if !tree.0.nodes().any(|n| matches!(n, LayoutNode::Slot(..))) {
                    return Ok(node.clone());
                }
                tree.clone()
            };
            if !layout.0.expand(&resolve)? {
                return Ok(mlua::Value::Nil);
            }
            layout.into_lua(lua)
        },
    )?;
    // A structural source borrows retained leaves. Roll back accidental
    // allocations rather than leaking another view on each geometry change.
    m.private_declaration_fn(
        "compose_view",
        &["factory", "ctx"],
        |_, (factory, ctx): (mlua::Function, mlua::Table)| {
            let scope = smelt_core::lua::reg::RegistrationScope::new();
            let node = factory.call::<Option<LuaUiLayout>>(ctx)?;
            if !scope.is_empty() {
                return Err(LuaError::external("layout composers must reuse existing views; create views and registrations in a ui.slot source"));
            }
            Ok(node)
        },
    )?;
    m.private_fn(
        "build_view",
        &["factory", "ctx", "previous"],
        |_,
         (factory, ctx, previous): (
            smelt_core::lua::lua_type::LuaCallback<(mlua::Table,), Option<LuaUiLayout>>,
            mlua::Table,
            Option<LuaUiLayout>,
        )|
         -> LuaResult<(Option<LuaUiLayout>, Option<smelt_core::lua::reg::LuaReg>)> {
            use smelt_core::lua::reg::RegistrationScope;
            let scope = RegistrationScope::new();
            let Some(node) = factory.into_inner().call::<Option<LuaUiLayout>>(ctx)? else {
                return Ok((None, None));
            };
            let leaves =
                crate::lua::with_app(|app| crate::lua::ui_ops::layout_leaves(app, &node.0))?
                    .map_err(LuaError::external)?;
            for leaf in leaves {
                let (kind, id) = match leaf {
                    crate::lua::paint::LeafKind::Window(id) => ("window", id.0),
                    crate::lua::paint::LeafKind::Paint(id) => ("paint", id.0),
                };
                if !RegistrationScope::owns(kind, id) {
                    return Err(LuaError::external(
                        "view factory must return fresh leaves owned by this view",
                    ));
                }
            }
            // Slot expansion can collapse a split. Validate those trees at
            // mount, when their children and actual split handles are known.
            if !node.0.nodes().any(|n| matches!(n, LayoutNode::Slot(..))) {
                crate::lua::with_app(|app| {
                    crate::lua::ui_ops::validate_view_layout(
                        app,
                        &node.0,
                        previous.as_ref().map(|node| &node.0),
                    )
                })?
                .map_err(LuaError::external)?;
            }
            Ok((Some(node), Some(scope.finish())))
        },
    )?;

    m.fn_("measure", "Measure a node against a width and height budget and return its natural width and height, using the same natural sizes, window wrapping and frames as the compositor. Does not paint or run retained renderers. Give Paint leaves a `size`; a Paint without one has no natural size.", &["node", "width", "height"], |_, (node, width, height): (LuaUiLayout, u16, u16)| -> LuaResult<(u16, u16)> {
        crate::lua::with_app(|app| crate::lua::ui_ops::measure_layout(app, &node.0, (width, height)))?.map_err(LuaError::external)
    })?;

    m.fn_("leaves", "Return a node's live Win and Paint handles in declaration order, without duplicates. Frames are not leaves. Useful for wiring interaction and invalidation across a composed view.", &["node"], |_, (node,): (LuaUiLayout,)| -> LuaResult<Vec<LuaLeaf>> {
        crate::lua::with_app(|app| crate::lua::ui_ops::layout_leaves(app, &node.0))?
            .map(|leaves| leaves.into_iter().map(LuaLeaf).collect())
            .map_err(LuaError::external)
    })?;

    m.declaration_fn("split", "Create a retained split handle independent of its children. `axis` is `\"horizontal\"` (side by side) or `\"vertical\"` (stacked). Call `split:layout(first, second)` in composers; rebuilding the children keeps the sizing. Handle methods inspect, restore, reset, resize or equalize this exact split. `win:resize(\"width\" | \"height\", delta)` targets the nearest enclosing split on that axis.", &["axis", "opts"],
        |lua, (axis, opts): (String, Option<SplitOpts>)| -> LuaResult<LuaSplit> {
            let axis = match axis.as_str() {
                "horizontal" => Axis::Horizontal,
                "vertical" => Axis::Vertical,
                _ => return Err(LuaError::external("split axis must be horizontal or vertical")),
            };
            create_split(lua, axis, opts.unwrap_or_default())
        })?;

    Ok(())
}
