//! Lua → ui helpers: overlay open, picker construction, list/input window
//! recipes.
//!
//! Overlay sizing is driven entirely by `opts.layout` - a `LayoutTree` built
//! from `smelt.ui.layout.leaf` / `.vbox` / `.hbox`. The overlay's outer size
//! comes from `LayoutTree::natural_size_with` evaluated against the current
//! terminal extent every frame; resize tracks automatically. To pin a width or
//! height, wrap the inner tree in a one-slot vbox/hbox with a `Length(N)` /
//! `Percentage(N)` constraint. Shared pointer and window resize operations
//! write `Overlay::size_override`.

use crate::app::TuiApp;
use crate::smelt_edit::layout::PaintId;
use crate::smelt_edit::{
    add_signed_row, BodyDrag, Callback, CallbackResult, Constraint, Decoration, DragConfig,
    LayoutTree, Overlay, Payload, ResizeConfig, RowIndex, WinEvent, WinId,
};
use crate::smelt_edit::{Align, Anchor, Corner};
use crossterm::event::{KeyCode, KeyModifiers};

/// Resolve a Lua-built layout description against host-owned windows, paints,
/// and dialog stages. Window leaves are returned for first-frame pre-rendering.
pub(crate) fn build_layout_tree(
    app: &mut TuiApp,
    node: &crate::lua::api::overlay_layout::LayoutNode,
    window_leaves: &mut Vec<WinId>,
) -> Result<(Constraint, LayoutTree), String> {
    use crate::lua::api::overlay_layout::{ContainerKind, LayoutNode};

    let (constraint, mut tree, chrome) = match node {
        LayoutNode::DialogStage { id } => {
            let modal = app
                .ui
                .docked_surface(*id)
                .map(crate::smelt_edit::DockedSurface::modal)
                .ok_or_else(|| format!("layout references missing docked dialog {}", id.0))?;
            let tree = app
                .docked_dialog_stage_layout(*id)
                .ok_or_else(|| format!("layout references missing docked dialog {}", id.0))?;
            if let Some(leaves) = app.ui.modal_leaves(modal) {
                window_leaves.extend_from_slice(leaves);
            }
            return Ok((Constraint::Fill, tree));
        }
        LayoutNode::Leaf {
            raw_id,
            chrome,
            collapse_when_empty,
            natural,
        } => {
            let leaf = app.resolve_leaf_id(*raw_id).ok_or_else(|| {
                format!("layout leaf references missing window/paint id {raw_id}")
            })?;
            let mut tree = match leaf {
                crate::lua::paint::LeafKind::Window(window) => {
                    window_leaves.push(window);
                    LayoutTree::leaf(window)
                }
                crate::lua::paint::LeafKind::Paint(paint) => LayoutTree::leaf(paint),
            };
            if let Some(natural) = natural.clone() {
                tree = tree.with_natural(natural);
            }
            let constraint = if let crate::lua::paint::LeafKind::Window(window) = leaf {
                if *collapse_when_empty && window_buffer_empty_pub(app, window) {
                    Constraint::Length(0)
                } else {
                    Constraint::Fill
                }
            } else {
                Constraint::Fill
            };
            (constraint, tree, chrome)
        }
        LayoutNode::Frame { child, chrome } => {
            let (_, child) = build_layout_tree(app, child, window_leaves)?;
            (Constraint::Fill, LayoutTree::frame(child), chrome)
        }
        LayoutNode::Split {
            split,
            children,
            chrome,
        } => {
            let (_, first) = build_layout_tree(app, &children[0], window_leaves)?;
            let (_, second) = build_layout_tree(app, &children[1], window_leaves)?;
            (
                Constraint::Fill,
                LayoutTree::split(split.clone(), first, second),
                chrome,
            )
        }
        LayoutNode::Container {
            kind,
            items,
            chrome,
            gap,
        } => {
            let mut tree_items = Vec::with_capacity(items.len());
            for item in items {
                let (_, child_tree) = build_layout_tree(app, &item.node, window_leaves)?;
                tree_items.push((item.constraint, child_tree));
            }
            let tree = match kind {
                ContainerKind::Vbox => LayoutTree::vbox(tree_items),
                ContainerKind::Hbox => LayoutTree::hbox(tree_items),
            };
            (Constraint::Fill, tree.with_gap(*gap), chrome)
        }
    };
    let target = tree.chrome_mut();
    target.border = chrome.border;
    target.title = chrome.title.clone();
    target.padding = chrome.padding;
    target.justify = chrome.justify;
    Ok((constraint, tree))
}

/// Validate the lowered tree, including opaque dialog stages, against the other
/// registered presentation trees. Callers exclude the tree they are replacing,
/// or identify splits in the replaced subtree when replacing part of a tree.
pub(crate) fn validate_split_mounts<'a>(
    tree: &LayoutTree,
    existing: impl Iterator<Item = &'a LayoutTree>,
    replaced: impl Fn(crate::smelt_edit::layout::SplitId) -> bool,
) -> Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    let duplicate = tree.splits().any(|split| !ids.insert(split.id()));
    if duplicate
        || (!ids.is_empty()
            && existing
                .flat_map(LayoutTree::splits)
                .any(|split| ids.contains(&split.id()) && !replaced(split.id())))
    {
        return Err("a split handle can be mounted only once at a time".into());
    }
    Ok(())
}

pub(crate) fn open_overlay(app: &mut TuiApp, opts: mlua::Table) -> Result<u64, String> {
    // Parse the full opts up front so a named re-open refreshes the whole
    // layout (not just title/border) - structural edits to a plugin's
    // overlay tree hot-reload in place. `size_override` on the existing
    // overlay is left intact so user-resized panels stay resized.
    let name: Option<String> = opts.get::<Option<String>>("name").ok().flatten();
    let title = crate::lua::parse::title(opts.get::<mlua::Value>("title").ok(), &|group| {
        app.ui.theme().lookup(group)
    })
    .map_err(|e| format!("overlay title: {e}"))?;
    let layout_ud: mlua::AnyUserData = opts
        .get("layout")
        .map_err(|_| "overlay.open: missing `layout = <smelt.ui.layout.* userdata>`".to_string())?;
    let layout_node = {
        let borrowed = layout_ud
            .borrow::<crate::lua::api::overlay_layout::LuaUiLayout>()
            .map_err(|e| format!("overlay.open: `layout` must be a smelt.ui.layout node: {e}"))?;
        borrowed.0.clone()
    };
    let (term_w, term_h) = app.ui.terminal_size();
    let anchor = parse_overlay_anchor(&opts, term_w, term_h)?;
    let reserve = match opts
        .get::<mlua::Value>("reserve")
        .map_err(|e| e.to_string())?
    {
        mlua::Value::Nil => false,
        mlua::Value::Boolean(value) => value,
        _ => return Err("overlay.reserve: expected boolean".into()),
    };
    if reserve
        && !matches!(anchor, Anchor::Win { attach: Align::N | Align::NW | Align::NE, row_offset, .. } if row_offset >= 0)
    {
        return Err(
            "overlay.reserve requires a top-anchored window overlay with non-negative row_offset"
                .into(),
        );
    }
    let border = crate::lua::parse::border(&opts).map_err(|e| format!("overlay border: {e}"))?;
    let blocks_agent: bool = opts.get("blocks_agent").unwrap_or(false);
    let transparent: bool = opts.get("transparent").unwrap_or(false);
    let modal: bool = opts.get("modal").unwrap_or(!transparent);
    let z: u16 = opts.get("z").unwrap_or(crate::content::layout::z::FLOATING);
    let draggable = parse_drag_config(opts.get::<mlua::Value>("draggable").ok())?;
    let resizable = parse_resize_config(opts.get::<mlua::Value>("resizable").ok())?;
    // The mouse passes through a transparent overlay, so it cannot be held
    // modal, dragged or resized.
    if transparent
        && (modal || draggable != DragConfig::none() || resizable != ResizeConfig::none())
    {
        return Err(
            "overlay.open: a transparent overlay cannot be modal, draggable or resizable".into(),
        );
    }
    // `width`/`height` resolve the overlay rect per-frame against the
    // terminal extent. Reuse the same constraint parser as `layout.vbox`
    // items so `"70%"`, `"max:60"`, `"fit"`, integer cells, etc. all work.
    // Default `Fit` sizes the overlay from its natural layout.
    let width = parse_overlay_constraint(&opts, "width", "overlay.width")?;
    let height = parse_overlay_constraint(&opts, "height", "overlay.height")?;
    // `max_width`/`max_height` are optional upper bounds applied after the
    // primary axis resolves. Lets `width = "fit"` + `max_width = "50%"`
    // express "shrink to content, cap at 50% of terminal".
    let max_width = parse_overlay_constraint_opt(&opts, "max_width", "overlay.max_width")?;
    let max_height = parse_overlay_constraint_opt(&opts, "max_height", "overlay.max_height")?;
    // `min_width`/`min_height` are the symmetric floors. Pairs with
    // `height = "fit"` + `min_height = 2` to express "shrink to content,
    // but never smaller than 2 cells".
    let min_width = parse_overlay_constraint_opt(&opts, "min_width", "overlay.min_width")?;
    let min_height = parse_overlay_constraint_opt(&opts, "min_height", "overlay.min_height")?;

    let mut window_leaves: Vec<WinId> = Vec::new();
    let (_root_constraint, layout) = build_layout_tree(app, &layout_node, &mut window_leaves)?;

    let replaced = name
        .as_deref()
        .and_then(|name| app.ui.named_overlay(name))
        .and_then(|id| app.ui.overlay(id));
    validate_split_mounts(
        &layout,
        app.ui
            .layout_trees()
            .filter(|tree| !replaced.is_some_and(|overlay| std::ptr::eq(*tree, &overlay.layout))),
        |_| false,
    )?;

    if let Some(ref n) = name {
        if let Some((id, ov)) = app.ui.reopen_named_overlay(n) {
            ov.frame_border = border;
            ov.frame_title = title;
            ov.set_layout(layout);
            ov.anchor = anchor;
            ov.reserve = reserve;
            ov.width = width;
            ov.height = height;
            ov.max_width = max_width;
            ov.max_height = max_height;
            ov.min_width = min_width;
            ov.min_height = min_height;
            ov.z = z;
            ov.modal = modal;
            ov.blocks_agent = blocks_agent;
            ov.transparent = transparent;
            ov.draggable = draggable;
            ov.resizable = resizable;
            app.ui.sync_overlay_modal(id);
            return Ok(id.0 as u64);
        }
    }

    prime_window_leaves(app, &window_leaves);

    let mut overlay = Overlay::new(layout, anchor)
        .with_owner(crate::smelt_edit::Owner::Lua)
        .with_frame(border, title)
        .with_z(z)
        .modal(modal)
        .blocks_agent(blocks_agent)
        .transparent(transparent)
        .drag_config(draggable)
        .resize_config(resizable)
        .with_width(width)
        .with_height(height)
        .with_max_width(max_width)
        .with_max_height(max_height)
        .with_min_width(min_width)
        .with_min_height(min_height);
    overlay.reserve = reserve;
    let id = app.ui.overlay_open(overlay);
    if let Some(n) = name {
        app.ui.name_overlay(n, id);
    }
    app.ui.prime_overlay_viewports();
    Ok(id.0 as u64)
}

/// First-frame prime: render every window leaf's buffer at its width so
/// wrap-driven gutters and intra-frame paints have something to read.
/// Subsequent frames hit the buffer's wrap cache.
fn prime_window_leaves(app: &mut TuiApp, window_leaves: &[WinId]) {
    let term_w = app.ui.terminal_size().0;
    for &win_id in window_leaves {
        let content_w = app.ui.win_content_width(win_id).unwrap_or(term_w);
        if let Some(buf_id) = app.ui.win(win_id).map(|w| w.buf) {
            if let Some(buf) = app.ui.buf_mut(buf_id) {
                buf.ensure_rendered_at(content_w);
            }
        }
    }
}

/// Show `layout_node` in open overlay `id`, keeping its other options.
/// Returns `false` without changing anything once the overlay is closed.
pub(crate) fn set_overlay_layout(
    app: &mut TuiApp,
    id: crate::smelt_edit::OverlayId,
    layout_node: &crate::lua::api::overlay_layout::LayoutNode,
) -> Result<bool, String> {
    if app.ui.overlay(id).is_none() {
        return Ok(false);
    }
    let mut window_leaves = Vec::new();
    let (_, layout) = build_layout_tree(app, layout_node, &mut window_leaves)?;
    let current = app.ui.overlay(id).map(|overlay| &overlay.layout);
    validate_split_mounts(
        &layout,
        app.ui
            .layout_trees()
            .filter(|tree| !current.is_some_and(|current| std::ptr::eq(*tree, current))),
        |_| false,
    )?;
    prime_window_leaves(app, &window_leaves);
    if let Some(overlay) = app.ui.overlay_mut(id) {
        overlay.set_layout(layout);
    }
    app.ui.sync_overlay_modal(id);
    app.ui.prime_overlay_viewports();
    Ok(true)
}

pub(crate) fn open_decoration(
    app: &mut TuiApp,
    owner: WinId,
    opts: mlua::Table,
) -> Result<crate::smelt_edit::DecorationId, String> {
    let layout_ud: mlua::AnyUserData = opts
        .get("layout")
        .map_err(|_| "win:decorate: missing `layout = <smelt.ui.layout.* userdata>`".to_string())?;
    let layout_node = {
        let borrowed = layout_ud
            .borrow::<crate::lua::api::overlay_layout::LuaUiLayout>()
            .map_err(|e| format!("win:decorate: `layout` must be a smelt.ui.layout node: {e}"))?;
        borrowed.0.clone()
    };
    let align = crate::lua::parse::align(
        opts.get::<String>("align").ok().as_deref(),
        crate::smelt_edit::Align::Center,
    )?;
    let row_offset: i32 = opts.get("row_offset").unwrap_or(0);
    let col_offset: i32 = opts.get("col_offset").unwrap_or(0);
    let z: u16 = opts.get("z").unwrap_or(0);
    let transparent: bool = opts.get("transparent").unwrap_or(false);
    let width = parse_overlay_constraint(&opts, "width", "decoration.width")?;
    let height = parse_overlay_constraint(&opts, "height", "decoration.height")?;
    let max_width = parse_overlay_constraint_opt(&opts, "max_width", "decoration.max_width")?;
    let max_height = parse_overlay_constraint_opt(&opts, "max_height", "decoration.max_height")?;
    let min_width = parse_overlay_constraint_opt(&opts, "min_width", "decoration.min_width")?;
    let min_height = parse_overlay_constraint_opt(&opts, "min_height", "decoration.min_height")?;

    let mut window_leaves = Vec::new();
    let (_root_constraint, layout) = build_layout_tree(app, &layout_node, &mut window_leaves)?;
    validate_split_mounts(&layout, app.ui.layout_trees(), |_| false)?;
    let (term_w, _) = app.ui.terminal_size();
    for &win_id in &window_leaves {
        let content_w = app.ui.win_content_width(win_id).unwrap_or(term_w);
        if let Some(buf_id) = app.ui.win(win_id).map(|w| w.buf) {
            if let Some(buf) = app.ui.buf_mut(buf_id) {
                buf.ensure_rendered_at(content_w);
            }
        }
    }

    let decoration = Decoration::new(owner, layout)
        .with_owner(crate::smelt_edit::Owner::Lua)
        .with_align(align)
        .with_offset(row_offset, col_offset)
        .with_z(z)
        .with_width(width)
        .with_height(height)
        .with_max_width(max_width)
        .with_max_height(max_height)
        .with_min_width(min_width)
        .with_min_height(min_height)
        .transparent(transparent);
    let id = app.ui.decoration_open(decoration);
    app.ui.prime_decoration_viewports();
    Ok(id)
}

fn parse_drag_config(raw: Option<mlua::Value>) -> Result<DragConfig, String> {
    match raw.unwrap_or(mlua::Value::Nil) {
        mlua::Value::Nil => Ok(DragConfig::none()),
        mlua::Value::Boolean(true) => Ok(DragConfig::floating()),
        mlua::Value::Boolean(false) => Ok(DragConfig::none()),
        mlua::Value::Table(t) => {
            let title = t.get("title").unwrap_or(false);
            let body = match t.get::<mlua::Value>("body").unwrap_or(mlua::Value::Nil) {
                mlua::Value::Nil | mlua::Value::Boolean(false) => BodyDrag::Never,
                mlua::Value::Boolean(true) => BodyDrag::Always,
                mlua::Value::String(s) if s.to_str().ok().as_deref() == Some("inert") => {
                    BodyDrag::Inert
                }
                other => {
                    return Err(format!(
                        "overlay.draggable.body must be boolean or 'inert', got {}",
                        other.type_name()
                    ));
                }
            };
            Ok(DragConfig { title, body })
        }
        other => Err(format!(
            "overlay.draggable must be boolean or table, got {}",
            other.type_name()
        )),
    }
}

fn parse_resize_config(raw: Option<mlua::Value>) -> Result<ResizeConfig, String> {
    match raw.unwrap_or(mlua::Value::Nil) {
        mlua::Value::Nil => Ok(ResizeConfig::none()),
        mlua::Value::Boolean(true) => Ok(ResizeConfig::floating()),
        mlua::Value::Boolean(false) => Ok(ResizeConfig::none()),
        mlua::Value::Table(t) => Ok(ResizeConfig {
            top: t.get("top").unwrap_or(false),
            right: t.get("right").unwrap_or(false),
            bottom: t.get("bottom").unwrap_or(false),
            left: t.get("left").unwrap_or(false),
            corners: t.get("corners").unwrap_or(false),
        }),
        other => Err(format!(
            "overlay.resizable must be boolean or table, got {}",
            other.type_name()
        )),
    }
}

/// Read `opts[key]` as a `Constraint` for the overlay's width or height.
/// Missing/`nil` defaults to `Fit` (read the layout's natural size on that
/// axis - back-compat with the original `natural_size_with` path). Any
/// shape accepted by `crate::lua::parse::constraint` is supported here.
fn parse_overlay_constraint(
    opts: &mlua::Table,
    key: &str,
    ctx: &str,
) -> Result<crate::smelt_edit::layout::Constraint, String> {
    let v: Option<mlua::Value> = opts.get(key).ok();
    if matches!(v, None | Some(mlua::Value::Nil)) {
        return Ok(crate::smelt_edit::layout::Constraint::Fit);
    }
    crate::lua::parse::constraint(v, ctx)
}

/// Twin of [`parse_overlay_constraint`] that returns `None` for absent /
/// `nil` values instead of defaulting to `Fit`. Used by `max_width` and
/// `max_height` where "unset" means "no cap" rather than "fit".
fn parse_overlay_constraint_opt(
    opts: &mlua::Table,
    key: &str,
    ctx: &str,
) -> Result<Option<crate::smelt_edit::layout::Constraint>, String> {
    let v: Option<mlua::Value> = opts.get(key).ok();
    if matches!(v, None | Some(mlua::Value::Nil)) {
        return Ok(None);
    }
    crate::lua::parse::constraint(v, ctx).map(Some)
}

/// Accept `target = <integer>` or `target = <Win userdata>`. Used by the
/// `anchor = "win"` / `"win_center"` paths so callers can hand the window
/// handle straight through without an explicit `.id` accessor.
fn parse_win_target(opts: &mlua::Table) -> Result<u64, String> {
    let raw: mlua::Value = opts
        .get("target")
        .map_err(|e| format!("anchor = 'win' requires target = <win or win_id>: {e}"))?;
    match raw {
        mlua::Value::Integer(n) if n >= 0 => Ok(n as u64),
        mlua::Value::Number(n) if n >= 0.0 => Ok(n as u64),
        mlua::Value::UserData(ud) => ud
            .borrow::<crate::lua::api::win::LuaWin>()
            .map(|w| w.id.0)
            .map_err(|e| format!("anchor = 'win': target userdata is not a Win: {e}")),
        other => Err(format!(
            "anchor = 'win': target must be a Win handle or integer id, got {}",
            other.type_name()
        )),
    }
}

/// Parse `opts.anchor` (plus anchor-specific extras) directly into a
/// `smelt_edit::Anchor`. The four dock variants resolve to literal screen
/// edges; the host has no `statusline` concept anymore, so plugins that
/// want their overlay to clear the Lua-allocated statusline pass the
/// statusline's row count via `opts.above_rows` (typically computed
/// from `smelt.statusline.win:rect().height`):
///
/// ```lua
/// local sl = smelt.statusline.win
/// smelt.overlay.new({
///   anchor = "dock_bottom",
///   above_rows = (sl and sl:rect() or {}).height or 0,
///   ...
/// })
/// ```
fn parse_overlay_anchor(opts: &mlua::Table, term_w: u16, term_h: u16) -> Result<Anchor, String> {
    match opts.get::<String>("anchor").ok().as_deref() {
        Some("dock_bottom") | None => {
            let above_rows: u16 = opts.get("above_rows").unwrap_or(0);
            Ok(Anchor::ScreenBottom { above_rows })
        }
        Some("dock_top") => Ok(Anchor::ScreenAt {
            row: 0,
            col: 0,
            corner: Corner::NW,
        }),
        Some("dock_left") => Ok(Anchor::ScreenAt {
            row: 0,
            col: 0,
            corner: Corner::NW,
        }),
        Some("dock_right") => Ok(Anchor::ScreenAt {
            row: 0,
            col: term_w.saturating_sub(1) as i32,
            corner: Corner::NE,
        }),
        Some("center") => Ok(Anchor::ScreenCenter),
        Some("screen_at") => {
            let corner =
                crate::lua::parse::corner(opts.get::<String>("corner").ok().as_deref(), Corner::NW);
            let row: u16 = opts.get("row").unwrap_or(0);
            let col: u16 = opts.get("col").unwrap_or(0);
            let abs_row = match corner {
                Corner::NW | Corner::NE => row as i32,
                Corner::SW | Corner::SE => term_h.saturating_sub(1) as i32 - row as i32,
            };
            let abs_col = match corner {
                Corner::NW | Corner::SW => col as i32,
                Corner::NE | Corner::SE => term_w.saturating_sub(1) as i32 - col as i32,
            };
            Ok(Anchor::ScreenAt {
                row: abs_row,
                col: abs_col,
                corner,
            })
        }
        Some("win") => {
            let target_id: u64 = parse_win_target(opts)?;
            let target = PaintId::from(WinId(target_id));
            // `attach` selects one of nine alignment points inside the
            // target rect (`nw|n|ne|w|center|e|sw|s|se`); the same point on
            // the overlay rect is mapped to it. Defaults to `nw`.
            let attach =
                crate::lua::parse::align(opts.get::<String>("attach").ok().as_deref(), Align::NW)?;
            let row_offset: i32 = opts.get("row_offset").unwrap_or(0);
            let col_offset: i32 = opts.get("col_offset").unwrap_or(0);
            Ok(Anchor::Win {
                target,
                attach,
                row_offset,
                col_offset,
            })
        }
        Some(other) => Err(format!(
            "overlay anchor: unknown '{other}' (expected dock_bottom|dock_top|dock_left|dock_right|center|screen_at|win)"
        )),
    }
}

/// Fire `Submit` on list `leaf` with its selected row.
pub(crate) fn submit_list(app: &mut TuiApp, leaf: WinId) {
    let Some(index) = app.ui.win(leaf).map(|w| w.cursor_abs_row() as usize) else {
        return;
    };
    let lua = &app.lua;
    let mut lua_invoke =
        |handle: crate::smelt_edit::LuaHandle, win: WinId, payload: &crate::smelt_edit::Payload| {
            lua.queue_invocation(handle, win, payload);
        };
    app.ui.fire_win_event(
        leaf,
        WinEvent::Submit,
        Payload::Selection { index },
        &mut lua_invoke,
    );
}

/// Adjust `scroll_top` so `target` falls within `[scroll, scroll + height)`. `height`
/// is the leaf's painted viewport height (rows). Falls back to top-edge-only when
/// height is unknown.
fn scroll_to_show(scroll: RowIndex, target: RowIndex, height: Option<u16>) -> RowIndex {
    match height {
        Some(h) if h >= 1 => {
            let h = h as RowIndex;
            if target < scroll {
                target
            } else if target >= scroll.saturating_add(h) {
                target + 1 - h
            } else {
                scroll
            }
        }
        _ => {
            if target < scroll {
                target
            } else {
                scroll
            }
        }
    }
}

/// Place `leaf`'s cursor at `target` (clamped to its document or buffer), keep the
/// row on-screen by nudging `scroll_top`, and emit `SelectionChanged` if the position
/// actually moved. Used by both the absolute (`set_cursor_row`) and relative
/// (`move_cursor`) entry points.
fn apply_cursor(app: &mut TuiApp, leaf: WinId, target: RowIndex) {
    let buf_id = match app.ui.win(leaf) {
        Some(w) => w.buf,
        None => return,
    };
    let line_count = app
        .ui
        .win(leaf)
        .and_then(|win| win.row_source())
        .map(|source| source.snapshot().total_rows)
        .unwrap_or_else(|| {
            app.ui
                .buf(buf_id)
                .map_or(0, |buf| buf.line_count() as RowIndex)
        });
    if line_count == 0 {
        return;
    }
    let max = line_count.saturating_sub(1);
    let target = target.min(max);
    let viewport = app.ui.paint_rect(PaintId::from(leaf)).map(|r| r.height);
    let (win, buf) = app.ui.win_and_buf_mut(leaf, buf_id);
    let (Some(win), Some(buf)) = (win, buf) else {
        return;
    };
    let abs = win.cursor_abs_row();
    let scroll_top = scroll_to_show(win.scroll_top(), target, viewport);
    win.pin_scroll(scroll_top);
    // Re-anchor even on the same row: retained renderers may have replaced
    // earlier text, making the cursor's byte position stale.
    win.jump_to_row(buf, target, viewport.unwrap_or(0));
    if abs != target {
        fire_selection_changed(app, leaf, target);
    }
}

/// Emit `SelectionChanged` for list `leaf`, now at `row`.
pub(crate) fn fire_selection_changed(app: &mut TuiApp, leaf: WinId, row: RowIndex) {
    let lua = &app.lua;
    let mut lua_invoke =
        |handle: crate::smelt_edit::LuaHandle, win: WinId, payload: &crate::smelt_edit::Payload| {
            lua.queue_invocation(handle, win, payload);
        };
    app.ui.fire_win_event(
        leaf,
        crate::smelt_edit::WinEvent::SelectionChanged,
        crate::smelt_edit::Payload::Selection {
            index: row as usize,
        },
        &mut lua_invoke,
    );
}

/// Move `leaf`'s cursor by `delta` rows (clamped to its document or buffer) and emit
/// `SelectionChanged`. Used by external panels (e.g. an input docked next to a list)
/// to drive selection without holding focus on the list itself.
pub(crate) fn move_cursor(app: &mut TuiApp, leaf: WinId, delta: isize) {
    let abs = match app.ui.win(leaf) {
        Some(w) => w.cursor_abs_row(),
        None => return,
    };
    let target = add_signed_row(abs, delta);
    apply_cursor(app, leaf, target);
}

/// Move `leaf`'s cursor to an absolute row for its Lua owner, which acts on
/// its own move, so no `CursorMoved` or `Scrolled` reports it.
pub(crate) fn set_cursor_row(app: &mut TuiApp, leaf: WinId, row: RowIndex) {
    apply_cursor(app, leaf, row);
    acknowledge_view(app, leaf);
}

/// Acknowledge a move of `leaf`'s view by its Lua owner. See
/// [`crate::smelt_edit::Window::acknowledge_view`].
pub(crate) fn acknowledge_view(app: &mut TuiApp, leaf: WinId) {
    if let Some(win) = app.ui.win_mut(leaf) {
        win.acknowledge_view();
    }
}

/// Read the current cursor row of `leaf` (0-based), or `None` if the leaf doesn't exist.
pub(crate) fn cursor_row(app: &TuiApp, leaf: WinId) -> Option<RowIndex> {
    if leaf == crate::app::TRANSCRIPT_WIN {
        if let Some(row) = app.conversation.transcript().pending_cursor_row() {
            return Some(row);
        }
    }
    app.ui.win(leaf).map(|w| w.cursor_abs_row())
}

/// Inclusive first and last row of `leaf`'s active Vim Visual selection.
pub(crate) fn visual_rows(app: &TuiApp, leaf: WinId) -> Option<(RowIndex, RowIndex)> {
    let win = app.ui.win(leaf)?;
    win.visual_rows(app.ui.buf(win.buf)?)
}

/// A built-in window kind a Lua window declaration can name.
pub(crate) enum LeafKind {
    /// A single-line text input showing `placeholder` while empty.
    Input { placeholder: String },
    /// A navigable list whose selection starts at `initial_cursor`.
    List { initial_cursor: RowIndex },
}

/// Make `leaf` the kind its declaration names, or a plain window. A
/// redeclared window replaces its previous kind; only a `created` one also
/// starts its view where the kind does.
///
/// An input joins native scope `input`, whose actions edit the line and
/// submit it (see [`edit_input`] and [`submit_input`]). A key fallback below
/// the keymap scopes inserts printable chars and paste, and fires
/// `WinEvent::Dismiss` on Esc or Ctrl-C when the window listens for it.
/// Every edit also fires `WinEvent::TextChanged`. A non-empty placeholder is
/// rendered as virtual text while the buffer remains empty; Backspace and
/// horizontal movement are no-ops while only the placeholder is visible. A
/// new input's cursor starts after any text it already has.
///
/// A list gets a list surface with a highlighted selection, at
/// `initial_cursor` when new. Its keys come from the `list` keymap scope.
pub(crate) fn declare_leaf_kind(
    app: &mut TuiApp,
    leaf: WinId,
    kind: Option<LeafKind>,
    created: bool,
) {
    if app.ui.win(leaf).is_none() {
        return;
    }
    let _ = app.ui.win_clear_key_fallback(leaf);
    app.ui.set_base_scope(leaf, None);
    match kind {
        None => {}
        Some(LeafKind::Input { placeholder }) => {
            declare_input_leaf(app, leaf, placeholder);
            if created {
                // Typing continues any text the input starts with.
                let text = input_line(&app.ui, leaf);
                if let Some(win) = app.ui.win_mut(leaf) {
                    win.reset_cursor();
                    win.set_cursor_byte_single_line(&text, text.len());
                }
            }
        }
        Some(LeafKind::List { initial_cursor }) => {
            let focusable = app.ui.win(leaf).is_some_and(|w| w.accepts_focus());
            app.ui.configure_win_for_lua(leaf, |config| {
                config.set_list_selection_highlight(true);
                config.surface = crate::smelt_edit::WindowSurface::list(focusable);
            });
            app.ui.set_base_scope(leaf, Some("list"));
            if created {
                place_list_cursor(app, leaf, initial_cursor);
            }
        }
    }
}

fn place_list_cursor(app: &mut TuiApp, leaf: WinId, initial_cursor: RowIndex) {
    let Some(buf_id) = app.ui.win(leaf).map(|w| w.buf) else {
        return;
    };
    let line_count = app.ui.buf(buf_id).map(|b| b.line_count()).unwrap_or(0);
    let viewport = app
        .ui
        .paint_rect(PaintId::from(leaf))
        .map(|r| r.height)
        .unwrap_or(0);
    let max = line_count.saturating_sub(1) as RowIndex;
    let target = initial_cursor.min(max);
    let (win, buf) = app.ui.win_and_buf_mut(leaf, buf_id);
    if let (Some(win), Some(buf)) = (win, buf) {
        win.jump_to_row(buf, target, viewport);
        if target > 0 {
            win.pending_scroll_to_cursor = true;
        }
    }
}

fn declare_input_leaf(app: &mut TuiApp, leaf: WinId, placeholder: String) {
    app.set_placeholder(leaf, placeholder.clone());
    app.ui.set_base_scope(leaf, Some("input"));

    let fallback: Callback = Callback::Rust(Box::new(move |ctx| match &ctx.payload {
        Payload::Key {
            code: KeyCode::Esc, ..
        }
        | Payload::Key {
            code: KeyCode::Char('c'),
            mods: KeyModifiers::CONTROL,
        } => {
            if ctx.ui.has_win_event(ctx.win, WinEvent::Dismiss) {
                let content = input_line(ctx.ui, ctx.win);
                CallbackResult::Event(WinEvent::Dismiss, Payload::Text { content })
            } else {
                CallbackResult::Pass
            }
        }
        Payload::Key {
            code: KeyCode::Char(c),
            mods,
        } if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) => {
            let command = crate::line_input::EditCommand::InsertChar(*c);
            edit_result(apply_input_edit(ctx.ui, ctx.win, &placeholder, command))
        }
        Payload::Key { .. } => CallbackResult::Pass,
        Payload::Paste { content } => {
            let command = crate::line_input::EditCommand::InsertText(content.clone());
            edit_result(apply_input_edit(ctx.ui, ctx.win, &placeholder, command))
        }
        _ => CallbackResult::Consumed,
    }));
    let _ = app.ui.win_set_key_fallback(leaf, fallback);
}

/// Apply line edit `command` to input `leaf`, firing `TextChanged` when the
/// text changed.
pub(crate) fn edit_input(app: &mut TuiApp, leaf: WinId, command: crate::line_input::EditCommand) {
    let placeholder = app
        .prompt
        .placeholder_text(leaf)
        .unwrap_or_default()
        .to_string();
    if let Some(content) = apply_input_edit(&mut app.ui, leaf, &placeholder, command) {
        fire_input_event(app, leaf, WinEvent::TextChanged, content);
    }
}

/// Fire `Submit` on input `leaf` with its text.
pub(crate) fn submit_input(app: &mut TuiApp, leaf: WinId) {
    let content = input_line(&app.ui, leaf);
    fire_input_event(app, leaf, WinEvent::Submit, content);
}

fn fire_input_event(app: &mut TuiApp, leaf: WinId, event: WinEvent, content: String) {
    let lua = &app.lua;
    let mut lua_invoke =
        |handle: crate::smelt_edit::LuaHandle, win: WinId, payload: &crate::smelt_edit::Payload| {
            lua.queue_invocation(handle, win, payload);
        };
    app.ui
        .fire_win_event(leaf, event, Payload::Text { content }, &mut lua_invoke);
}

fn edit_result(changed: Option<String>) -> CallbackResult {
    match changed {
        Some(content) => CallbackResult::Event(WinEvent::TextChanged, Payload::Text { content }),
        None => CallbackResult::Consumed,
    }
}

/// The text of input `leaf`. A shown placeholder is not text: the line is empty.
fn input_line(ui: &crate::smelt_edit::Ui, leaf: WinId) -> String {
    ui.win(leaf)
        .and_then(|w| ui.buf(w.buf))
        .and_then(|b| b.get_line(0).map(|s| s.to_string()))
        .unwrap_or_default()
}

/// Apply `command` to the line of input `leaf`. The placeholder hides while
/// the line has text and shows again when an edit empties it. Returns the new
/// text when the edit changed it.
fn apply_input_edit(
    ui: &mut crate::smelt_edit::Ui,
    leaf: WinId,
    placeholder: &str,
    command: crate::line_input::EditCommand,
) -> Option<String> {
    let old = input_line(ui, leaf);
    let (cursor, anchor) = ui
        .win(leaf)
        .map(|w| (w.cpos(), w.selection_anchor()))
        .unwrap_or((0, None));
    let mut edit = crate::line_input::LineEdit::with_selection(old.clone(), cursor, anchor);
    edit.apply(command);
    let new = edit.text().to_string();
    if new == old && new.is_empty() {
        return None;
    }
    if let Some(buf) = ui.win_buf_mut(leaf) {
        buf.set_lines(0, 1, vec![new.clone()]);
        let mark = new.is_empty().then(|| placeholder.to_string());
        crate::content::prompt_buf::set_placeholder_extmark(buf, mark);
    }
    if let Some(win) = ui.win_mut(leaf) {
        win.set_cursor_byte_single_line(&new, edit.cursor());
        win.set_selection_anchor(edit.selection_anchor().filter(|_| !new.is_empty()));
    }
    (new != old).then_some(new)
}

// ── Picker ───────────────────────────────────────────────────────────

pub(crate) fn open_picker(app: &mut TuiApp, opts: mlua::Table) -> Result<WinId, String> {
    let items_tbl: mlua::Table = opts
        .get("items")
        .map_err(|e| format!("picker items: {e}"))?;
    let mut items: Vec<crate::picker::PickerItem> = Vec::new();
    for pair in items_tbl.sequence_values::<mlua::Value>() {
        let v = pair.map_err(|e| format!("picker item: {e}"))?;
        items.push(parse_picker_item(app, &v)?);
    }
    if items.is_empty() {
        return Err("picker.open: items must be non-empty".into());
    }

    let placement_str: String = opts
        .get("placement")
        .ok()
        .unwrap_or_else(|| "center".to_string());
    let placement = match placement_str.as_str() {
        "bottom" => crate::picker::PickerPlacement::ScreenBottom,
        "cursor" => crate::picker::PickerPlacement::Cursor,
        "prompt_docked" => crate::picker::PickerPlacement::PromptDocked { max_rows: 8 },
        _ => crate::picker::PickerPlacement::ScreenCenter,
    };
    // prompt_docked is non-focusable (keys flow to the prompt); other placements own dispatch.
    let focusable = !matches!(
        placement,
        crate::picker::PickerPlacement::PromptDocked { .. }
    );

    crate::picker::open(
        app,
        items,
        0,
        placement,
        crate::picker::PickerOptions {
            focusable,
            blocks_agent: false,
            owned_by: crate::smelt_edit::Owner::Lua,
        },
    )
    .ok_or_else(|| "picker.open: failed to create overlay".to_string())
}

// ── Helpers ──────────────────────────────────────────────────────────

pub(crate) fn parse_picker_item(
    app: &TuiApp,
    v: &mlua::Value,
) -> Result<crate::picker::PickerItem, String> {
    match v {
        mlua::Value::String(s) => Ok(crate::picker::PickerItem::new(
            s.to_string_lossy().to_string(),
        )),
        mlua::Value::Table(t) => {
            let label: String = t
                .get("label")
                .map_err(|e| format!("picker item.label: {e}"))?;
            let mut item = crate::picker::PickerItem::new(label);
            if let Ok(desc) = t.get::<String>("description") {
                item = item.with_description(desc);
            }
            if let Some(prefix) = t.get::<Option<String>>("prefix").ok().flatten() {
                item = item.with_prefix(prefix);
            }
            let groups = |name: &str| app.ui.theme().lookup(name);
            let style = |key: &str| {
                let value = t
                    .get::<mlua::Value>(key)
                    .map_err(|e| format!("picker item.{key}: {e}"))?;
                crate::lua::parse::resolved_style(value, &groups)
                    .map_err(|e| format!("picker item.{key}: {e}"))
            };
            Ok(item
                .with_prefix_style(style("prefix_style")?)
                .with_label_style(style("label_style")?))
        }
        other => Err(format!(
            "picker item: expected string or table, got {}",
            other.type_name()
        )),
    }
}

pub(crate) fn window_buffer_empty_pub(app: &TuiApp, win: WinId) -> bool {
    window_buffer_empty(app, win)
}

fn window_buffer_empty(app: &TuiApp, win: WinId) -> bool {
    let Some(buf_id) = app.ui.win(win).map(|w| w.buf) else {
        return false;
    };
    app.ui
        .buf(buf_id)
        .map(|b| {
            let n = b.line_count();
            n == 0 || (n == 1 && b.lines()[0].is_empty())
        })
        .unwrap_or(false)
}
