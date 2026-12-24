//! Lower Lua layouts, mount overlays and decorations, and configure windows.

use crate::app::TuiApp;
use crate::smelt_edit::layout::{Constraint, PaintId};
use crate::smelt_edit::{
    add_signed_row, BodyDrag, Callback, CallbackResult, Decoration, DragConfig, LayoutTree,
    Overlay, Payload, ResizeConfig, RowIndex, WinEvent, WinId,
};
use crate::smelt_edit::{Align, Anchor, Corner};
use crossterm::event::{KeyCode, KeyModifiers};
use mlua::Error as LuaError;
use smelt_core::lua::options::LuaOptions;

use crate::keymap::TextAction;
use crate::text_edit::{self, EditCtx};

/// Resolve a Lua-built layout description against host-owned windows, paints,
/// and dialog stages. Window leaves are returned for first-frame pre-rendering.
pub(crate) fn build_layout_tree(
    app: &mut TuiApp,
    node: &crate::lua::api::overlay_layout::LayoutNode,
    window_leaves: &mut Vec<WinId>,
) -> Result<LayoutTree, String> {
    use crate::lua::api::overlay_layout::{ContainerKind, LayoutNode};

    Ok(match node {
        LayoutNode::Slot(..) => return Err("unmounted ui.slot in layout".into()),
        LayoutNode::DialogStage { id } => {
            let modal = app
                .ui
                .docked_surface(*id)
                .map(crate::smelt_edit::DockedSurface::modal)
                .ok_or_else(|| format!("layout references missing docked dialog {}", id.0))?;
            let tree = app
                .ui
                .docked_surface_layout(*id)
                .ok_or_else(|| format!("layout references missing docked dialog {}", id.0))?;
            if let Some(leaves) = app.ui.modal_leaves(modal) {
                window_leaves.extend_from_slice(leaves);
            }
            tree
        }
        LayoutNode::Leaf { raw_id, natural } => {
            let leaf = app.resolve_leaf_id(*raw_id).ok_or_else(|| {
                format!("layout leaf references missing window/paint id {raw_id}")
            })?;
            let tree = match leaf {
                crate::lua::paint::LeafKind::Window(window) => {
                    window_leaves.push(window);
                    LayoutTree::leaf(window)
                }
                crate::lua::paint::LeafKind::Paint(paint) => LayoutTree::leaf(paint),
            };
            match natural {
                Some(natural) => tree.with_natural(natural.clone()),
                None => tree,
            }
        }
        LayoutNode::Frame { child, chrome } => {
            let child = build_layout_tree(app, child, window_leaves)?;
            // A frame directly around a bare leaf becomes the leaf's own chrome,
            // so title targets resolve to the framed window.
            if let Some(region) = &chrome.region {
                let mut tree = if child.chrome().region.is_some() {
                    LayoutTree::frame(child)
                } else {
                    child
                };
                tree.chrome_mut().region = Some(region.clone());
                return Ok(tree);
            }
            let bare_leaf = matches!(&child, LayoutTree::Leaf { chrome, .. }
                if chrome.border.is_none() && chrome.title.is_none() && chrome.padding == 0 && chrome.region.is_none());
            let mut tree = if bare_leaf {
                child
            } else {
                LayoutTree::frame(child)
            };
            let target = tree.chrome_mut();
            target.border = chrome.border;
            target.title = chrome.title.clone();
            target.padding = chrome.padding;
            tree
        }
        LayoutNode::Split { split, children } => {
            let first = build_layout_tree(app, &children[0], window_leaves)?;
            let second = build_layout_tree(app, &children[1], window_leaves)?;
            LayoutTree::split(split.clone(), first, second)
        }
        LayoutNode::Container {
            kind,
            items,
            gap,
            justify,
        } => {
            let mut tree_items = Vec::with_capacity(items.len());
            for item in items {
                let child_tree = build_layout_tree(app, &item.node, window_leaves)?;
                tree_items.push((item.constraint, child_tree));
            }
            let tree = match kind {
                ContainerKind::Vbox => LayoutTree::vbox(tree_items),
                ContainerKind::Hbox => LayoutTree::hbox(tree_items),
            };
            tree.with_gap(*gap).with_justify(*justify)
        }
    })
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

pub(crate) fn validate_view_layout(
    app: &mut TuiApp,
    node: &crate::lua::api::overlay_layout::LayoutNode,
    previous: Option<&crate::lua::api::overlay_layout::LayoutNode>,
) -> Result<(), String> {
    use crate::lua::api::overlay_layout::LayoutNode;
    let tree = build_layout_tree(app, node, &mut Vec::new())?;
    let replaced: std::collections::HashSet<_> = previous
        .into_iter()
        .flat_map(LayoutNode::nodes)
        .filter_map(|node| match node {
            LayoutNode::Split { split, .. } => Some(split.id()),
            _ => None,
        })
        .collect();
    validate_split_mounts(&tree, app.ui.layout_trees(), |id| replaced.contains(&id))
}

pub(crate) fn measure_layout(
    app: &mut TuiApp,
    node: &crate::lua::api::overlay_layout::LayoutNode,
    cap: (u16, u16),
) -> Result<(u16, u16), String> {
    let tree = build_layout_tree(app, node, &mut Vec::new())?;
    Ok(app.ui.measure_layout(&tree, cap))
}

pub(crate) fn layout_leaves(
    app: &mut TuiApp,
    node: &crate::lua::api::overlay_layout::LayoutNode,
) -> Result<Vec<crate::lua::paint::LeafKind>, String> {
    use crate::lua::api::overlay_layout::LayoutNode;
    use crate::lua::paint::LeafKind;
    let mut leaves = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for node in node.nodes() {
        match node {
            LayoutNode::Leaf { raw_id, .. } => {
                let leaf = app.resolve_leaf_id(*raw_id).ok_or_else(|| {
                    format!("layout leaf references missing window/paint id {raw_id}")
                })?;
                if seen.insert(*raw_id) {
                    leaves.push(leaf);
                }
            }
            LayoutNode::DialogStage { id } => {
                let modal = app
                    .ui
                    .docked_surface(*id)
                    .ok_or_else(|| format!("layout references missing docked dialog {}", id.0))?
                    .modal();
                if let Some(windows) = app.ui.modal_leaves(modal) {
                    leaves.extend(
                        windows
                            .iter()
                            .copied()
                            .filter(|win| seen.insert(win.0))
                            .map(LeafKind::Window),
                    );
                }
            }
            LayoutNode::Slot(..)
            | LayoutNode::Frame { .. }
            | LayoutNode::Split { .. }
            | LayoutNode::Container { .. } => {}
        }
    }
    Ok(leaves)
}

pub(crate) fn set_window_keymap(
    app: &mut TuiApp,
    window: crate::smelt_edit::WinId,
    key: crate::smelt_edit::KeyBind,
    callback: crate::smelt_edit::Callback,
) {
    let previous = app.ui.win_set_keymap(window, key, callback);
    crate::lua::drop_displaced_lua_handle(app, previous);
}

pub(crate) fn clear_window_keymap(
    app: &mut TuiApp,
    window: crate::smelt_edit::WinId,
    key: crate::smelt_edit::KeyBind,
    callback_id: u64,
) -> bool {
    let previous = app.ui.win_clear_keymap(window, key, callback_id);
    let removed = previous.is_some();
    crate::lua::drop_displaced_lua_handle(app, previous);
    removed
}

pub(crate) fn clear_window_event(
    app: &mut TuiApp,
    window: crate::smelt_edit::WinId,
    event: crate::smelt_edit::WinEvent,
    callback_id: u64,
) -> bool {
    let previous = app.ui.win_clear_event_by_id(window, event, callback_id);
    let removed = previous.is_some();
    crate::lua::drop_displaced_lua_handle(app, previous);
    removed
}

pub(crate) fn clear_paint_event(
    app: &mut TuiApp,
    paint: crate::smelt_edit::layout::PaintId,
    event: crate::smelt_edit::WinEvent,
    callback_id: u64,
) -> bool {
    let previous = app.ui.leaf_clear_event_by_id(paint, event, callback_id);
    let removed = previous.is_some();
    crate::lua::drop_displaced_lua_handle(app, previous);
    removed
}

/// Put `owner` in keymap scope `name`, whose actions are Lua callbacks.
pub(crate) fn set_scope(
    app: &mut TuiApp,
    owner: crate::smelt_edit::ScopeOwner,
    name: String,
    actions: std::collections::HashMap<String, u64>,
) {
    let actions = actions
        .into_iter()
        .map(|(action, id)| (action, crate::smelt_edit::LuaHandle(id)))
        .collect();
    let displaced = app.ui.set_scope(owner, name, actions);
    app.release_lua_callbacks(displaced);
}

pub(crate) fn set_input_text(app: &mut TuiApp, window: crate::smelt_edit::WinId, text: &str) {
    let normalized = crate::text_edit::normalize_single_line(text);
    let Some(buffer_id) = app.ui.win(window).map(|window| window.buf) else {
        return;
    };
    let placeholder = app.prompt.placeholders.text(window).map(str::to_string);
    if let Some(buffer) = app.ui.buf_mut(buffer_id) {
        buffer.set_lines(0, buffer.line_count(), vec![normalized.clone()]);
        if normalized.is_empty() {
            if let Some(placeholder) = placeholder {
                crate::content::prompt_buf::set_placeholder_extmark(buffer, Some(placeholder));
            }
        } else {
            crate::content::prompt_buf::set_placeholder_extmark(buffer, Some(String::new()));
        }
    }
    if let Some(window) = app.ui.win_mut(window) {
        window.set_cursor_byte_single_line(&normalized, normalized.len());
        window.clear_selection_anchor();
    }
}

pub(crate) fn reveal_position(
    app: &mut TuiApp,
    window: crate::smelt_edit::WinId,
    row: u64,
    top_padding: u64,
    bottom_padding: u64,
    cursor: bool,
) {
    let transcript_scroll_intent = (window == crate::app::TRANSCRIPT_WIN)
        .then_some(crate::app::reveal::RevealScrollIntent::Position);
    app.reveal_position(
        window,
        crate::smelt_edit::DocPosition { row, byte_col: 0 },
        crate::app::reveal::RevealOptions {
            top_padding,
            bottom_padding,
            cursor,
            transcript_scroll_intent,
        },
    );
}

pub(crate) fn open_overlay(
    app: &mut TuiApp,
    mut opts: LuaOptions,
    layout_node: &crate::lua::api::overlay_layout::LayoutNode,
) -> mlua::Result<crate::smelt_edit::OverlayId> {
    let name = opts.string("name")?;
    let title = crate::lua::parse::title(opts.get("title")?, &|group| app.ui.theme().lookup(group))
        .map_err(|e| LuaError::external(format!("overlay title: {e}")))?;
    let anchor = parse_overlay_anchor(&mut opts)?;
    let reserve = opts.boolean("reserve")?.unwrap_or(false);
    if reserve
        && !matches!(anchor, Anchor::Win { attach: Align::N | Align::NW | Align::NE, row_offset, .. } if row_offset >= 0)
    {
        return Err(LuaError::external(
            "overlay.reserve requires a top-anchored window overlay with non-negative row_offset",
        ));
    }
    let border = crate::lua::parse::border(opts.get("border")?)
        .map_err(|e| LuaError::external(format!("overlay border: {e}")))?;
    let blocks_agent = opts.boolean("blocks_agent")?.unwrap_or(false);
    let transparent = opts.boolean("transparent")?.unwrap_or(false);
    let input = opts
        .get::<Option<crate::lua::api::win::LuaWin>>("input")?
        .map(|win| win.id);
    let modal = opts.boolean("modal")?.unwrap_or(false);
    // It would wait for a user who cannot see it.
    if modal && !app.lua.core_shared().frontend().shows_ui() {
        return Err(LuaError::external(
            "a session has no screen for this dialog; ask with `smelt.question.ask`, or open it where `smelt.frontend.shows_ui()`",
        ));
    }
    if let Some(win) = input {
        if modal || !app.ui.win(win).is_some_and(|w| w.accepts_focus()) {
            return Err(LuaError::external(
                "overlay.input requires a focusable window and a non-modal overlay",
            ));
        }
    }
    let z = opts.get::<Option<_>>("z")?.unwrap_or(Overlay::DEFAULT_Z);
    let draggable = parse_drag_config(opts.get("draggable")?)?;
    let resizable = parse_resize_config(opts.get("resizable")?)?;
    // The mouse passes through a transparent overlay, so it cannot be held
    // modal, dragged or resized.
    if transparent
        && (modal || draggable != DragConfig::none() || resizable != ResizeConfig::none())
    {
        return Err(LuaError::external(
            "overlay.open: a transparent overlay cannot be modal, draggable or resizable",
        ));
    }
    let size = parse_size(&mut opts, "overlay")?;
    opts.finish()?;

    let existing = name.as_deref().and_then(|name| app.ui.named_overlay(name));
    let layout = prepare_surface_layout(app, layout_node, existing).map_err(LuaError::external)?;

    let mut overlay = Overlay::new(layout, anchor)
        .with_owner(crate::smelt_edit::Owner::Lua)
        .with_frame(border, title)
        .with_z(z)
        .modal(modal)
        .blocks_agent(blocks_agent)
        .transparent(transparent)
        .drag_config(draggable)
        .resize_config(resizable)
        .with_width(size.width)
        .with_height(size.height)
        .with_max_width(size.max_width)
        .with_max_height(size.max_height)
        .with_min_width(size.min_width)
        .with_min_height(size.min_height);
    overlay.input = input;
    overlay.reserve = reserve;
    let id = if let Some(id) = existing {
        app.ui.redeclare_overlay(id, overlay);
        let released = app
            .ui
            .clear_scope(crate::smelt_edit::ScopeOwner::Overlay(id));
        app.release_lua_callbacks(released);
        id
    } else {
        let id = app.ui.overlay_open(overlay);
        if let Some(name) = name {
            app.ui.name_overlay(name, id);
        }
        id
    };
    app.ui.prime_overlay_viewports();
    Ok(id)
}

/// Check split ownership before priming window buffers for first-frame paints.
/// A replacement may reuse splits in its own previous layout.
fn prepare_surface_layout(
    app: &mut TuiApp,
    node: &crate::lua::api::overlay_layout::LayoutNode,
    replacing: Option<crate::smelt_edit::OverlayId>,
) -> Result<LayoutTree, String> {
    let mut window_leaves = Vec::new();
    let layout = build_layout_tree(app, node, &mut window_leaves)?;
    let previous = replacing.and_then(|id| app.ui.overlay(id));
    validate_split_mounts(
        &layout,
        app.ui
            .layout_trees()
            .filter(|tree| !previous.is_some_and(|overlay| std::ptr::eq(*tree, &overlay.layout))),
        |_| false,
    )?;
    let term_w = app.ui.terminal_size().0;
    for win_id in window_leaves {
        let content_w = app.ui.win_content_width(win_id).unwrap_or(term_w);
        if let Some(buf_id) = app.ui.win(win_id).map(|w| w.buf) {
            if let Some(buf) = app.ui.buf_mut(buf_id) {
                buf.ensure_rendered_at(content_w);
            }
        }
    }
    Ok(layout)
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
    let layout = prepare_surface_layout(app, layout_node, Some(id))?;
    app.ui.set_overlay_layout(id, layout);
    app.ui.prime_overlay_viewports();
    Ok(true)
}

pub(crate) fn open_decoration(
    app: &mut TuiApp,
    owner: WinId,
    opts: mlua::Table,
) -> mlua::Result<crate::smelt_edit::DecorationId> {
    let mut opts = LuaOptions::new(opts, "win:decorate");
    let layout_ud: mlua::AnyUserData = opts
        .get("layout")
        .map_err(|_| LuaError::external("win:decorate: missing `layout = <smelt.ui.Node>`"))?;
    let layout_node = layout_ud
        .borrow::<crate::lua::api::overlay_layout::LuaUiLayout>()
        .map_err(|e| {
            LuaError::external(format!(
                "win:decorate: `layout` must be a smelt.ui.Node: {e}"
            ))
        })?;
    let align = crate::lua::parse::align(opts.string("align")?.as_deref(), Align::Center)
        .map_err(LuaError::external)?;
    let row_offset = opts.get::<Option<_>>("row_offset")?.unwrap_or(0);
    let col_offset = opts.get::<Option<_>>("col_offset")?.unwrap_or(0);
    let z = opts.get::<Option<_>>("z")?.unwrap_or(0);
    let transparent = opts.boolean("transparent")?.unwrap_or(false);
    let size = parse_size(&mut opts, "decoration")?;
    opts.finish()?;

    let layout = prepare_surface_layout(app, &layout_node.0, None).map_err(LuaError::external)?;

    let decoration = Decoration::new(owner, layout)
        .with_owner(crate::smelt_edit::Owner::Lua)
        .with_align(align)
        .with_offset(row_offset, col_offset)
        .with_z(z)
        .with_width(size.width)
        .with_height(size.height)
        .with_max_width(size.max_width)
        .with_max_height(size.max_height)
        .with_min_width(size.min_width)
        .with_min_height(size.min_height)
        .transparent(transparent);
    let id = app.ui.decoration_open(decoration);
    app.ui.prime_decoration_viewports();
    Ok(id)
}

fn parse_drag_config(raw: mlua::Value) -> mlua::Result<DragConfig> {
    match raw {
        mlua::Value::Nil | mlua::Value::Boolean(false) => Ok(DragConfig::none()),
        mlua::Value::Boolean(true) => Ok(DragConfig::floating()),
        mlua::Value::Table(t) => {
            let mut opts = LuaOptions::new(t, "overlay.draggable");
            let title = opts.boolean("title")?.unwrap_or(false);
            let body = match opts.get::<mlua::Value>("body")? {
                mlua::Value::Nil | mlua::Value::Boolean(false) => BodyDrag::Never,
                mlua::Value::Boolean(true) => BodyDrag::Always,
                mlua::Value::String(s) if s.to_str().ok().as_deref() == Some("inert") => {
                    BodyDrag::Inert
                }
                other => {
                    return Err(LuaError::external(format!(
                        "overlay.draggable.body must be boolean or 'inert', got {}",
                        other.type_name()
                    )));
                }
            };
            opts.finish()?;
            Ok(DragConfig { title, body })
        }
        other => Err(LuaError::external(format!(
            "overlay.draggable must be boolean or table, got {}",
            other.type_name()
        ))),
    }
}

fn parse_resize_config(raw: mlua::Value) -> mlua::Result<ResizeConfig> {
    match raw {
        mlua::Value::Nil | mlua::Value::Boolean(false) => Ok(ResizeConfig::none()),
        mlua::Value::Boolean(true) => Ok(ResizeConfig::floating()),
        mlua::Value::Table(t) => {
            let mut opts = LuaOptions::new(t, "overlay.resizable");
            let config = ResizeConfig {
                top: opts.boolean("top")?.unwrap_or(false),
                right: opts.boolean("right")?.unwrap_or(false),
                bottom: opts.boolean("bottom")?.unwrap_or(false),
                left: opts.boolean("left")?.unwrap_or(false),
                corners: opts.boolean("corners")?.unwrap_or(false),
            };
            opts.finish()?;
            Ok(config)
        }
        other => Err(LuaError::external(format!(
            "overlay.resizable must be boolean or table, got {}",
            other.type_name()
        ))),
    }
}

struct SurfaceSize {
    width: Constraint,
    height: Constraint,
    min_width: Option<Constraint>,
    min_height: Option<Constraint>,
    max_width: Option<Constraint>,
    max_height: Option<Constraint>,
}

fn parse_size(opts: &mut LuaOptions, context: &str) -> mlua::Result<SurfaceSize> {
    let mut read = |key| {
        opts.get::<Option<mlua::Value>>(key)?
            .map(|value| {
                crate::lua::parse::constraint(Some(value), &format!("{context}.{key}"))
                    .map_err(LuaError::external)
            })
            .transpose()
    };
    Ok(SurfaceSize {
        width: read("width")?.unwrap_or(Constraint::Fit),
        height: read("height")?.unwrap_or(Constraint::Fit),
        min_width: read("min_width")?,
        min_height: read("min_height")?,
        max_width: read("max_width")?,
        max_height: read("max_height")?,
    })
}

fn parse_win_target(raw: mlua::Value) -> mlua::Result<WinId> {
    match raw {
        mlua::Value::Integer(n) if n >= 0 => Ok(WinId(n as u64)),
        mlua::Value::UserData(ud) => Ok(ud.borrow::<crate::lua::api::win::LuaWin>()?.id),
        other => Err(LuaError::external(format!(
            "anchor = 'win': target must be a Win handle or integer id, got {}",
            other.type_name()
        ))),
    }
}

/// Region anchors retain their target name, not a snapshot of its geometry.
fn parse_overlay_anchor(opts: &mut LuaOptions) -> mlua::Result<Anchor> {
    let attach = |opts: &mut LuaOptions| {
        crate::lua::parse::align(opts.string("attach")?.as_deref(), Align::NW)
            .map_err(LuaError::external)
    };
    match opts.string("anchor")?.as_deref() {
        Some("dock_bottom") | None => Ok(Anchor::ScreenBottom {
            above_rows: opts.get::<Option<_>>("above_rows")?.unwrap_or(0),
        }),
        Some("dock_top" | "dock_left") => Ok(Anchor::ScreenInset {
            row: 0,
            col: 0,
            corner: Corner::NW,
        }),
        Some("dock_right") => Ok(Anchor::ScreenInset {
            row: 0,
            col: 0,
            corner: Corner::NE,
        }),
        Some("center") => Ok(Anchor::ScreenCenter),
        Some("cursor") => Ok(Anchor::Cursor {
            corner: crate::lua::parse::corner(opts.string("corner")?.as_deref())?,
            row_offset: opts.get::<Option<_>>("row_offset")?.unwrap_or(0),
            col_offset: opts.get::<Option<_>>("col_offset")?.unwrap_or(0),
        }),
        Some("screen_at") => Ok(Anchor::ScreenInset {
            row: opts.get::<Option<_>>("row")?.unwrap_or(0),
            col: opts.get::<Option<_>>("col")?.unwrap_or(0),
            corner: crate::lua::parse::corner(opts.string("corner")?.as_deref())?,
        }),
        Some(kind @ ("region" | "popup")) => {
            let target = opts.string("target")?.filter(|s| !s.is_empty())
                .ok_or_else(|| LuaError::external("overlay target: expected a non-empty region name"))?.into();
            if kind == "popup" {
                let fallback = opts.get::<Option<crate::lua::api::win::LuaWin>>("fallback")
                    .map_err(|e| LuaError::external(format!("popup fallback: {e}")))?
                    .map(|win| win.id);
                return Ok(Anchor::Popup { target, fallback });
            }
            Ok(Anchor::Region { target, attach: attach(opts)? })
        }
        Some("win") => Ok(Anchor::Win {
            target: PaintId::from(parse_win_target(opts.get("target")?)?),
            attach: attach(opts)?,
            row_offset: opts.get::<Option<_>>("row_offset")?.unwrap_or(0),
            col_offset: opts.get::<Option<_>>("col_offset")?.unwrap_or(0),
        }),
        Some(other) => Err(LuaError::external(format!(
            "overlay anchor: unknown '{other}' (expected dock_bottom|dock_top|dock_left|dock_right|center|cursor|screen_at|win|region|popup)"
        ))),
    }
}

/// Fire `Submit` on `leaf` with its selected row.
pub(crate) fn submit_row(app: &mut TuiApp, leaf: WinId) {
    let Some(index) = app.ui.win(leaf).map(|w| w.cursor_abs_row() as usize) else {
        return;
    };
    app.ui.fire_win_event(
        leaf,
        WinEvent::Submit,
        Payload::Selection { index },
        &mut app.lua.ui_callback(),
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
    let Some(win) = app.ui.win(leaf) else { return };
    let buf_id = win.buf;
    let Some(buf) = app.ui.buf(buf_id) else {
        return;
    };
    let line_count = if win.row_source().is_some() || win.has_current_materialized_rows(buf) {
        win.scroll_row_total(buf)
    } else {
        buf.line_count() as RowIndex
    };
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
    app.ui.fire_win_event(
        leaf,
        crate::smelt_edit::WinEvent::SelectionChanged,
        crate::smelt_edit::Payload::Selection {
            index: row as usize,
        },
        &mut app.lua.ui_callback(),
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

/// Scroll `leaf` for its Lua owner.
pub(crate) fn scroll_window(
    app: &mut TuiApp,
    leaf: WinId,
    command: crate::app::transcript_scroll::WindowScrollCommand,
) {
    app.scroll_window(leaf, command);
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
    /// A single-line text input.
    Input,
    /// A navigable list whose selection starts at 0-based row `cursor`.
    List { cursor: RowIndex },
}

/// Make `leaf` the kind its declaration names, or a plain window. A
/// redeclared window replaces its previous kind; only a `created` one also
/// starts its view where the kind does.
///
/// An input joins native scope `input`, whose actions edit the line and
/// submit it (see [`edit_input`] and [`submit_input`]). A key fallback below
/// the keymap scopes inserts printable chars and paste, and fires
/// `WinEvent::Dismiss` on Esc or Ctrl-C when the window listens for it.
/// Every edit also fires `WinEvent::TextChanged`. Its placeholder is
/// rendered as virtual text while the buffer remains empty; Backspace and
/// horizontal movement are no-ops while only the placeholder is visible. A
/// new input's cursor starts after any text it already has.
///
/// A list gets a list surface with a highlighted selection, at `cursor`
/// when new. Its keys come from the `list` keymap scope.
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
        Some(LeafKind::Input) => {
            declare_input_leaf(app, leaf);
            if created {
                // Typing continues any text the input starts with.
                let text = input_line(&app.ui, leaf);
                if let Some(win) = app.ui.win_mut(leaf) {
                    win.reset_cursor();
                    win.set_cursor_byte_single_line(&text, text.len());
                }
            }
        }
        Some(LeafKind::List { cursor }) => {
            let focusable = app.ui.win(leaf).is_some_and(|w| w.accepts_focus());
            app.ui.configure_win_for_lua(leaf, |config| {
                config.set_list_selection_highlight(true);
                config.surface = crate::smelt_edit::WindowSurface::list(focusable);
            });
            app.ui.set_base_scope(leaf, Some("list"));
            if created {
                place_list_cursor(app, leaf, cursor);
            }
        }
    }
}

fn place_list_cursor(app: &mut TuiApp, leaf: WinId, cursor: RowIndex) {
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
    let target = cursor.min(max);
    let (win, buf) = app.ui.win_and_buf_mut(leaf, buf_id);
    if let (Some(win), Some(buf)) = (win, buf) {
        win.jump_to_row(buf, target, viewport);
        if target > 0 {
            win.pending_scroll_to_cursor = true;
        }
    }
}

fn declare_input_leaf(app: &mut TuiApp, leaf: WinId) {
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
                CallbackResult::Event(
                    WinEvent::Dismiss,
                    Payload::Text {
                        content: content.into(),
                    },
                )
            } else {
                CallbackResult::Pass
            }
        }
        Payload::Key {
            code: KeyCode::Char(c),
            mods,
        } if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) => {
            edit_result(edit_input_line(ctx.ui, ctx.win, |edit| {
                text_edit::ops::insert_char(edit, *c);
            }))
        }
        Payload::Key { .. } => CallbackResult::Pass,
        Payload::Paste { content } => {
            let line = text_edit::normalize_single_line(content);
            if line.is_empty() {
                return CallbackResult::Consumed;
            }
            edit_result(edit_input_line(ctx.ui, ctx.win, |edit| {
                text_edit::paste(edit, &line);
            }))
        }
        _ => CallbackResult::Consumed,
    }));
    let _ = app.ui.win_set_key_fallback(leaf, fallback);
}

/// Run `action` on input `leaf`, firing `TextChanged` when the text changed.
pub(crate) fn edit_input(app: &mut TuiApp, leaf: WinId, action: TextAction) {
    let now = app.core.clock.instant_now();
    let clipboard = &mut app.core.clipboard;
    let changed = edit_input_line(&mut app.ui, leaf, |edit| {
        text_edit::run_action(edit, action, clipboard, now);
    });
    if input_line(&app.ui, leaf).is_empty() {
        let placeholder = app.prompt.placeholders.text(leaf).map(str::to_string);
        if let Some(buf) = app.ui.win_buf_mut(leaf) {
            crate::content::prompt_buf::set_placeholder_extmark(buf, placeholder);
        }
    }
    if let Some(content) = changed {
        fire_input_event(app, leaf, WinEvent::TextChanged, content);
    }
}

/// Fire `Submit` on input `leaf` with its text.
pub(crate) fn submit_input(app: &mut TuiApp, leaf: WinId) {
    let content = input_line(&app.ui, leaf);
    fire_input_event(app, leaf, WinEvent::Submit, content);
}

fn fire_input_event(app: &mut TuiApp, leaf: WinId, event: WinEvent, content: String) {
    app.ui.fire_win_event(
        leaf,
        event,
        Payload::Text {
            content: content.into(),
        },
        &mut app.lua.ui_callback(),
    );
}

fn edit_result(changed: Option<String>) -> CallbackResult {
    match changed {
        Some(content) => CallbackResult::Event(
            WinEvent::TextChanged,
            Payload::Text {
                content: content.into(),
            },
        ),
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

/// Run `edit` on the line of input `leaf`, hiding the placeholder once the
/// line has text. [`edit_input`] shows it again when an edit empties the
/// line; the key fallback's edits only insert. Returns the new text when the
/// edit changed it.
fn edit_input_line(
    ui: &mut crate::smelt_edit::Ui,
    leaf: WinId,
    edit: impl FnOnce(&mut EditCtx<'_>),
) -> Option<String> {
    let old = input_line(ui, leaf);
    let buf = ui.win(leaf)?.buf;
    let (Some(win), Some(buf)) = ui.win_and_buf_mut(leaf, buf) else {
        return None;
    };
    buf.adopt_lines_as_source();
    edit(&mut EditCtx { buf, win });
    buf.sync_after_edit(win.viewport.map_or(80, |v| v.content_width));
    let new = buf.source().to_owned();
    win.set_cursor_byte_single_line(&new, win.cpos());
    if !new.is_empty() {
        crate::content::prompt_buf::set_placeholder_extmark(buf, None);
    }
    (new != old).then_some(new)
}
