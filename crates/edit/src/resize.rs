//! Layout-owned resizing shared by pointer gestures, keyboard chords and Lua.

use super::*;
use layout::{Axis, ResolvedLayout, ResolvedSplit, SplitId};

pub(super) struct ResolvedOverlay {
    pub id: OverlayId,
    pub rect: Rect,
    pub z: u16,
    pub transparent: bool,
    pub layout: ResolvedLayout,
}

pub(super) struct ResolvedDecoration {
    pub owner: WinId,
    pub rect: Rect,
    pub transparent: bool,
    pub layout: ResolvedLayout,
}

/// Current geometry for one input operation or frame. Do not cache across
/// mutations: natural-size providers and retained split handles can change
/// independently of the host's layout tree.
pub(super) struct ResolvedUiLayout {
    pub root: ResolvedLayout,
    pub overlays: Vec<ResolvedOverlay>,
    pub decorations: Vec<ResolvedDecoration>,
}

impl ResolvedUiLayout {
    pub fn layouts(&self) -> impl DoubleEndedIterator<Item = &ResolvedLayout> {
        std::iter::once(&self.root)
            .chain(self.decorations.iter().map(|surface| &surface.layout))
            .chain(self.overlays.iter().map(|surface| &surface.layout))
    }

    pub fn split(&self, id: SplitId) -> Option<&ResolvedSplit> {
        self.layouts().rev().find_map(|layout| layout.split(id))
    }
}

impl Ui {
    pub(super) fn resolve_scene(&self) -> ResolvedUiLayout {
        let root = self.splits().resolve(self.surface.area(), self);
        let rects = root
            .leaves()
            .map(|(id, rect)| (WinId(id.0), rect))
            .collect();
        let overlays = self
            .resolve_overlays_with_rects(&rects, &root)
            .into_iter()
            .map(|(id, rect, overlay)| ResolvedOverlay {
                id,
                rect,
                z: overlay.z,
                transparent: overlay.transparent,
                layout: overlay.layout.resolve(rect, self),
            })
            .collect();
        let decorations = self
            .resolve_decorations_with_rects(&rects)
            .into_iter()
            .map(|(_, owner, rect, decoration)| ResolvedDecoration {
                owner,
                rect,
                transparent: decoration.transparent,
                layout: decoration.layout.resolve(rect, self),
            })
            .collect();
        ResolvedUiLayout {
            root,
            overlays,
            decorations,
        }
    }

    /// Current geometry for a mounted split. Resolve again after changing sizes,
    /// content measurements, or the layout, just as with `LayoutTree::resolve`.
    pub fn resolved_split(&self, id: SplitId) -> Option<ResolvedSplit> {
        self.resolve_scene().split(id).cloned()
    }

    pub(super) fn layout_hit_test(
        &self,
        resolved: &ResolvedLayout,
        x: u16,
        y: u16,
    ) -> Option<HitTarget> {
        if let Some(resolved) = resolved.divider_at(x, y) {
            let split = &resolved.split;
            let edges = match split.axis() {
                Axis::Horizontal => ResizeEdges::east(),
                Axis::Vertical => ResizeEdges::south(),
            };
            return Some(HitTarget::Chrome {
                owner: ChromeOwner::Split(split.id()),
                action: ChromeAction::Resize(edges),
            });
        }
        let id = resolved.leaf_at(x, y)?;
        let win = WinId(id.0);
        if let Some(window) = self.wins.get(&win) {
            if window
                .viewport
                .and_then(|viewport| viewport.scrollbar.map(|bar| (viewport, bar)))
                .is_some_and(|(viewport, bar)| bar.contains(viewport.rect, x, y))
            {
                return Some(HitTarget::Scrollbar { owner: win });
            }
            if let Some(target) = window.config().resizes {
                if !self.selectable_text_at(window, x, y) {
                    return Some(HitTarget::Chrome {
                        owner: ChromeOwner::Window(target),
                        action: ChromeAction::Resize(ResizeEdges::north()),
                    });
                }
            }
            Some(HitTarget::Window(win))
        } else {
            Some(HitTarget::Paint(id))
        }
    }

    fn selectable_text_at(&self, window: &Window, x: u16, y: u16) -> bool {
        window.supports_text_selection()
            && window
                .viewport
                .zip(self.buf(window.buf))
                .is_some_and(|(viewport, buf)| {
                    window.text_hit_at_cell(buf, x, y, viewport).is_selectable()
                })
    }

    /// Grow a window's nearest resizable ancestor along `axis` by signed cells.
    /// Split siblings absorb the inverse delta. Without a split, resize the
    /// containing overlay or docked dialog using its existing bounds.
    pub fn resize_window(&mut self, win: WinId, axis: Axis, delta: i32) -> bool {
        if !self.wins.contains_key(&win) {
            return false;
        }
        let delta = delta.clamp(-i32::from(u16::MAX), i32::from(u16::MAX));
        let scene = self.resolve_scene();
        let target = scene
            .layouts()
            .rev()
            .find_map(|layout| layout.split_for_leaf(win.into(), axis));
        if let Some((split, pane)) = target {
            split.resize(pane, delta);
            return true;
        }
        let owner = self
            .overlay_for_leaf(win)
            .map(ChromeOwner::Overlay)
            .or_else(|| {
                (axis == Axis::Vertical)
                    .then(|| {
                        self.docked_surfaces
                            .iter()
                            .find(|(_, surface)| surface.layout.contains_leaf(win))
                            .map(|(id, _)| ChromeOwner::Container(*id))
                    })
                    .flatten()
            });
        let Some(owner) = owner else { return false };
        let Some(rect) = self.chrome_owner_rect(owner) else {
            return false;
        };
        let edges = match (axis, owner) {
            (Axis::Horizontal, _) => ResizeEdges::east(),
            (Axis::Vertical, ChromeOwner::Container(_)) => ResizeEdges::north(),
            _ => ResizeEdges::south(),
        };
        self.resize_chrome(
            owner,
            rect,
            edges,
            if axis == Axis::Horizontal { delta } else { 0 },
            if edges.north {
                delta.saturating_neg()
            } else if axis == Axis::Vertical {
                delta
            } else {
                0
            },
        );
        true
    }

    /// Equalize every enclosing split without touching focus or document state.
    pub fn equalize_window(&self, win: WinId) -> bool {
        if !self.wins.contains_key(&win) {
            return false;
        }
        let mut found = false;
        for layout in self.resolve_scene().layouts() {
            for resolved in layout.splits() {
                if resolved.pane_for_leaf(win.into()).is_some() {
                    resolved.equalize();
                    found = true;
                }
            }
        }
        found
    }

    pub(crate) fn resize_chrome(
        &mut self,
        owner: ChromeOwner,
        rect: Rect,
        edges: ResizeEdges,
        dx: i32,
        dy: i32,
    ) {
        match owner {
            ChromeOwner::Overlay(id) => {
                let Some(index) = self.overlays.iter().position(|(oid, _)| *oid == id) else {
                    return;
                };
                let overlay = &self.overlays[index].1;
                let extent = self.overlay_extent_at(&overlay.anchor, self.terminal_size());
                let bounds = overlay_resize_bounds(overlay, extent, self);
                let (top, left, w, h) = resize_chrome_geometry(rect, edges, dx, dy, bounds);
                let overlay = &mut self.overlays[index].1;
                overlay.size_override = Some((w, h));
                overlay.anchor = anchor_after_resize(overlay.anchor.clone(), edges, top, left);
                // Resize listeners can recompose the overlay before the next paint.
                if self.listens_for(WinEvent::Resized) {
                    self.prime_overlay_viewports();
                }
            }
            ChromeOwner::Container(id) => {
                let Some(bounds) = self.docked_surface_resize_bounds(id) else {
                    return;
                };
                let (_, _, _, height) = resize_chrome_geometry(rect, edges, dx, dy, bounds);
                if let Some(surface) = self.docked_surface_mut(id) {
                    surface.height_override = Some(height);
                    surface.expanded = false;
                }
            }
            ChromeOwner::Window(win) => {
                let max = self.terminal_size().1.max(1);
                let (_, _, _, height) =
                    resize_chrome_geometry(rect, edges, dx, dy, (1, u16::MAX, 1, max));
                if let Some(window) = self.win_mut(win) {
                    window.height_override = Some(height);
                }
            }
            ChromeOwner::Split(_) => {}
        }
    }

    /// The surface whose edge the pointer is dragging, and which edges move.
    pub fn active_resize(&self) -> Option<(ChromeOwner, ResizeEdges)> {
        match self.capture {
            Some(HitTarget::Chrome {
                owner,
                action: ChromeAction::Resize(edges),
            }) => Some((owner, edges)),
            _ => None,
        }
    }

    /// Count a primary-button Down on a resize handle. The second one on the
    /// same cell restores the default size and returns the resized surface.
    pub fn reset_size_on_double_click(
        &mut self,
        x: u16,
        y: u16,
        now: std::time::Instant,
    ) -> Option<ChromeOwner> {
        let scene = self.resolve_scene();
        let hit = self.hit_test_in(&scene, x, y)?;
        let (owner, action) = match hit {
            HitTarget::Chrome { owner, action } => (owner, action),
            HitTarget::Paint(paint) => self.painted_chrome_at(&scene, paint, x, y)?,
            _ => return None,
        };
        if !matches!(action, ChromeAction::Resize(_)) {
            return None;
        }
        let double = self.click_count(x, y, hit, now) == 2;
        // A press on a painted handle is also a click on the paint, which
        // `resolve_split_mouse` counts.
        if !double {
            if matches!(hit, HitTarget::Chrome { .. }) {
                self.record_click(x, y, hit, now);
            }
            return None;
        }
        self.clear_capture();
        self.break_click_chain();
        match owner {
            ChromeOwner::Overlay(id) => {
                self.overlay_mut(id)?.size_override = None;
                if self.listens_for(WinEvent::Resized) {
                    self.prime_overlay_viewports();
                }
            }
            ChromeOwner::Container(id) => self.docked_surface_mut(id)?.height_override = None,
            ChromeOwner::Split(id) => {
                scene.split(id)?.split.reset();
            }
            ChromeOwner::Window(win) => self.win_mut(win)?.height_override = None,
        }
        Some(owner)
    }

    /// The chrome action of an overlay's paint leaf at a cell: overlays can
    /// draw their own frame.
    pub(crate) fn painted_chrome_at(
        &self,
        scene: &ResolvedUiLayout,
        paint: PaintId,
        x: u16,
        y: u16,
    ) -> Option<(ChromeOwner, ChromeAction)> {
        let id = self.overlay_for_paint(paint)?;
        let overlay = self.overlay(id)?;
        let rect = scene.overlays.iter().find(|o| o.id == id)?.rect;
        let movable = overlay.draggable.body != overlay::BodyDrag::Never;
        let action = chrome_action(rect, overlay.resizable, movable, x, y);
        Some((ChromeOwner::Overlay(id), action))
    }
}
