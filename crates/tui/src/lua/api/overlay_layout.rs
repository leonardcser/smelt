//! Layout-tree nodes built by the `smelt.ui` constructors and consumed by the
//! main layout composer, overlays, dialogs and decorations.
//!
//! Constraint vocabulary on item slots matches `Constraint`:
//! integer (cells), `"fit"`, `"fill"`, `"grow"`, `"N%"` (shorthand for `"pct:N"`),
//! `"min:N"`, `"max:N"`, `"pct:N"`, `"ratio:N/M"`, or the long table form
//! `{ kind = "...", n = N }`.

use crate::lua::parse::LuaStyle;
use crate::smelt_edit::layout::{
    Axis, Border, DividerStyles, Justify, Split, SplitOptions, SplitPane, SplitResizeMode,
    SplitSize,
};
use crate::smelt_edit::{Constraint, Natural, NaturalRef, StaticNatural};
use mlua::prelude::*;
use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField, LuaType};
use smelt_core::lua::module::LuaMod;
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

fn split_minimum(opts: Option<&mlua::Table>, key: &str) -> LuaResult<u16> {
    match opts
        .map(|opts| opts.get(key))
        .transpose()?
        .unwrap_or(mlua::Value::Nil)
    {
        mlua::Value::Nil => Ok(1),
        mlua::Value::Integer(n) => u16::try_from(n)
            .map_err(|_| LuaError::external(format!("{key} must be integer cells in 0..65535"))),
        _ => Err(LuaError::external(format!(
            "{key} must be integer cells in 0..65535"
        ))),
    }
}

fn create_split(lua: &Lua, axis: Axis, opts: Option<&mlua::Table>) -> LuaResult<LuaSplit> {
    let size = parse_split_size(
        opts.map(|opts| opts.get("size"))
            .transpose()?
            .unwrap_or(mlua::Value::Nil),
    )?;
    let mode = opts
        .map(|opts| opts.get::<Option<String>>("resize"))
        .transpose()?
        .flatten();
    let resize_mode = match mode.as_deref() {
        None | Some("proportional") => SplitResizeMode::Proportional,
        Some("cells") => SplitResizeMode::Cells,
        _ => {
            return Err(LuaError::external(
                "split resize must be cells or proportional",
            ))
        }
    };
    let first = split_minimum(opts, "min_first")?;
    let second = split_minimum(opts, "min_second")?;
    let styles = opts
        .map(|opts| opts.get::<Option<mlua::Table>>("divider"))
        .transpose()?
        .flatten()
        .map(|styles| -> LuaResult<_> {
            let normal: LuaStyle = styles.get("normal")?;
            let active = match styles.get::<Option<LuaStyle>>("active")? {
                Some(active) => active,
                None => LuaStyle::from_lua("SmeltResizeHandle".into_lua(lua)?, lua)?,
            };
            Ok(DividerStyles {
                normal: normal.resolve(),
                active: active.resolve(),
            })
        })
        .transpose()?;
    let pane = match opts
        .map(|opts| opts.get::<Option<String>>("pane"))
        .transpose()?
        .flatten()
        .as_deref()
    {
        None | Some("first") => SplitPane::First,
        Some("second") => SplitPane::Second,
        _ => return Err(LuaError::external("split pane must be first or second")),
    };
    let options = SplitOptions {
        pane,
        size,
        minimum: [first, second],
        resize_mode,
        styles,
    };
    let key = opts
        .map(|opts| opts.get::<Option<String>>("key"))
        .transpose()?
        .flatten();
    Ok(LuaSplit(match key {
        Some(key) => Split::keyed(axis, options, key),
        None => Split::new(axis, options),
    }))
}

struct SplitOpts(mlua::Table);

impl FromLua for SplitOpts {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(mlua::Table::from_lua(value, lua)?))
    }
}

impl LuaType for SplitOpts {
    fn lua_type() -> String {
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: "smelt.ui.SplitOpts",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.ui.SplitOpts"),
            doc: "Options for a two-pane resizable layout. Sizes include each child's frame. If the terminal cannot fit both minima, they shrink proportionally without discarding the preferred split.",
            fields: vec![
                LuaClassField { name: "pane", ty: "'first' | 'second'".into(), optional: true, doc: "Pane that size, persisted preferences and split:resize apply to. Defaults to first. Use second for a right or bottom panel." },
                LuaClassField { name: "size", ty: "integer | string".into(), optional: true, doc: "Initial size in cells, a percentage such as 30%, or ratio:N/M. Defaults to 50%." },
                LuaClassField { name: "key", ty: "string".into(), optional: true, doc: "Remember the size under this name. The split starts at the size the user last dragged it to, else smelt.settings.splits[key], else size. Each resize is saved." },
                LuaClassField { name: "resize", ty: "'cells' | 'proportional'".into(), optional: true, doc: "How user resizing is retained across terminal-size changes. Defaults to proportional; cells keeps a fixed width or height for the configured pane." },
                LuaClassField { name: "min_first", ty: "integer".into(), optional: true, doc: "Minimum first-pane size in cells; defaults to 1." },
                LuaClassField { name: "min_second", ty: "integer".into(), optional: true, doc: "Minimum second-pane size in cells; defaults to 1." },
                LuaClassField { name: "divider", ty: "{normal: table, active?: table}".into(), optional: true, doc: "Explicit divider styles, using fg, bg, bold, dim, italic, underline, crossedout, and reverse. normal is required; active, used while the divider is dragged, defaults to the theme's SmeltResizeHandle. Omit divider for the theme's SmeltSeparator and SmeltResizeHandle." },
            ],
        });
        "smelt.ui.SplitOpts".into()
    }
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

/// Parse `opts.size`. Accepts:
///   * `nil` - no override; the host's `LeafSizer` decides
///   * `{ w, h }` array - fixed natural size
///   * `smelt.ui.sizer(...)` userdata - shared mutable cell
fn parse_size(opts: Option<&mlua::Table>, ctx: &str) -> mlua::Result<Option<NaturalRef>> {
    let Some(t) = opts else { return Ok(None) };
    let v: mlua::Value = match t.get("size") {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    match v {
        mlua::Value::Nil => Ok(None),
        mlua::Value::Table(tbl) => {
            let w: u16 = tbl
                .get(1)
                .map_err(|e| mlua::Error::external(format!("{ctx}: missing width: {e}")))?;
            let h: u16 = tbl
                .get(2)
                .map_err(|e| mlua::Error::external(format!("{ctx}: missing height: {e}")))?;
            Ok(Some(Arc::new(StaticNatural(w, h)) as NaturalRef))
        }
        mlua::Value::UserData(ud) => {
            let m = ud.borrow::<LuaSizer>().map_err(|e| {
                mlua::Error::external(format!("{ctx}: expected a Sizer or {{w, h}} table: {e}"))
            })?;
            Ok(Some(
                Arc::new(LuaSizerNatural(m.inner.clone())) as NaturalRef
            ))
        }
        other => Err(mlua::Error::external(format!(
            "{ctx}: expected nil, {{w, h}}, or a Sizer; got {}",
            other.type_name()
        ))),
    }
}

/// Parse `smelt.ui.frame` options: `border`, `title` and `padding`.
fn parse_frame_chrome(
    lua: &Lua,
    opts: Option<&mlua::Table>,
    ctx: &str,
) -> Result<FrameChrome, String> {
    let Some(t) = opts else {
        return Ok(FrameChrome::default());
    };
    let border = match t.get::<mlua::Value>("border").map_err(|e| e.to_string())? {
        mlua::Value::Nil => None,
        value => crate::lua::parse::border(value).map_err(|e| format!("{ctx}.border: {e}"))?,
    };
    let title = crate::lua::parse::title(
        t.get::<mlua::Value>("title").ok(),
        &super::theme::groups(lua),
    )
    .map_err(|e| format!("{ctx}.title: {e}"))?;
    let padding = t.get::<u16>("padding").unwrap_or(0);
    Ok(FrameChrome {
        region: None,
        border,
        title,
        padding,
    })
}

/// Parse a box's `gap` and `justify` options.
fn parse_box_opts(opts: Option<&mlua::Table>, ctx: &str) -> Result<(u16, Justify), String> {
    let Some(t) = opts else {
        return Ok((0, Justify::Start));
    };
    let gap = t.get::<u16>("gap").unwrap_or(0);
    let justify = match t.get::<Option<String>>("justify").ok().flatten().as_deref() {
        None | Some("start") => Justify::Start,
        Some("space-between") | Some("space_between") => Justify::SpaceBetween,
        Some(other) => {
            return Err(format!(
                "{ctx}.justify: unknown value '{other}' (expected start|space-between)"
            ))
        }
    };
    Ok((gap, justify))
}

/// Read `items = { { node, width|height = ... }, ... }`
/// into a list of constrained slots. `axis_key` is `"width"` (hbox) or
/// `"height"` (vbox).
fn parse_items(t: &mlua::Table, axis_key: &str, ctx: &str) -> mlua::Result<Vec<LayoutItem>> {
    let mut out = Vec::new();
    for (i, pair) in t.sequence_values::<mlua::Table>().enumerate() {
        let item = pair?;
        // First positional element is the child node userdata.
        let node_ud: mlua::AnyUserData = item.get(1).map_err(|e| {
            mlua::Error::external(format!(
                "{ctx}.items[{}]: expected layout userdata at index 1: {e}",
                i + 1
            ))
        })?;
        let node = node_ud.borrow::<LuaUiLayout>()?.0.clone();
        let constraint = crate::lua::parse::constraint(
            item.get::<mlua::Value>(axis_key).ok(),
            &format!("{ctx}.items[{}].{axis_key}", i + 1),
        )
        .map_err(mlua::Error::external)?;
        out.push(LayoutItem { constraint, node });
    }
    Ok(out)
}

/// Register the node constructors and helpers on the `smelt.ui` module.
pub(crate) fn register_layout_constructors(m: &LuaMod) -> LuaResult<()> {
    m.declaration_fn(
        "leaf",
        "Wrap a Win or Paint handle into a leaf node. `opts.size` sets the leaf's natural size: a `{w, h}` table for a fixed size or a `smelt.ui.sizer(...)` handle the plugin can update live. Without it, windows report their content size and paints report none. Wrap the leaf in `smelt.ui.frame` for a border, title or padding.",
        &["win_or_paint", "opts"],
        |_, (target, opts): (mlua::Value, Option<mlua::Table>)| -> LuaResult<LuaUiLayout> {
            let raw_id = resolve_leaf_target(&target)?;
            let natural = parse_size(opts.as_ref(), "smelt.ui.leaf")?;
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
        "Wrap a subtree in a border, title and padding. `opts` accepts `border`, `title` and `padding` (uniform inner inset on all sides, inside any border). Title spans with an `id` fire the framed window's `press` event with `title = id` when the frame directly wraps a leaf. Natural size is the child's demand plus the frame; the child fills the inset area when the parent grows. Frames nest.",
        &["node", "opts"],
        |lua, (node, opts): (LuaUiLayout, Option<mlua::Table>)| -> LuaResult<LuaUiLayout> {
            let chrome = parse_frame_chrome(lua, opts.as_ref(), "smelt.ui.frame")
                .map_err(mlua::Error::external)?;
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
        "Vertical container. `items` is an array of `{ node, height = <constraint> }`. `\"grow\"` asks for the child's natural size like `\"fit\"` but shares available space like `\"fill\"`. `opts` accepts `gap` (minimum cells between children) and `justify = \"space-between\"` (put surplus cells into gaps).",
        &["items", "opts"],
        |_, (items_tbl, opts): (mlua::Table, Option<mlua::Table>)| -> LuaResult<LuaUiLayout> {
            let items = parse_items(&items_tbl, "height", "smelt.ui.vbox")?;
            let (gap, justify) =
                parse_box_opts(opts.as_ref(), "smelt.ui.vbox").map_err(mlua::Error::external)?;
            Ok(LuaUiLayout(LayoutNode::Container {
                kind: ContainerKind::Vbox,
                items,
                gap,
                justify,
            }))
        },
    )?;

    m.declaration_fn(
        "hbox",
        "Horizontal container. `items` is an array of `{ node, width = <constraint> }`. `\"grow\"` asks for the child's natural size like `\"fit\"` but shares available space like `\"fill\"`. `opts` accepts `gap` (minimum cells between children) and `justify = \"space-between\"` (put surplus cells into gaps).",
        &["items", "opts"],
        |_, (items_tbl, opts): (mlua::Table, Option<mlua::Table>)| -> LuaResult<LuaUiLayout> {
            let items = parse_items(&items_tbl, "width", "smelt.ui.hbox")?;
            let (gap, justify) =
                parse_box_opts(opts.as_ref(), "smelt.ui.hbox").map_err(mlua::Error::external)?;
            Ok(LuaUiLayout(LayoutNode::Container {
                kind: ContainerKind::Hbox,
                items,
                gap,
                justify,
            }))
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
            create_split(lua, axis, opts.as_ref().map(|opts| &opts.0))
        })?;

    Ok(())
}
