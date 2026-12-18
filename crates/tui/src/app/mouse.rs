//! Mouse event handling: wheel scrolling, drag-select, scrollbar drag, cell-click hit-testing.

use crate::app::transcript_scroll_trace::TranscriptScrollIntent;
use crate::app::{AppFocus, EventOutcome, TuiApp};
use crate::content::layout::HitRegion;
use crate::smelt_edit::{ChromeOwner, HitTarget, RowIndex, WinId};
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

/// `true` for the four wheel directions. Used to decide whether an event
/// merits a redraw after `Ui::dispatch_event` consumed it.
pub(crate) fn is_scroll_event(kind: MouseEventKind) -> bool {
    matches!(
        kind,
        MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight
    )
}

/// `true` for a left-button press. The dispatcher uses this to gate focus
/// promotion and yank-on-release.
pub(crate) fn is_left_down(kind: MouseEventKind) -> bool {
    matches!(kind, MouseEventKind::Down(MouseButton::Left))
}

/// Inspect the capture state immediately before and after `Ui::dispatch_event`.
/// Either edge counts: capture starts on Down, while Up clears it during
/// dispatch.
pub(crate) fn is_scrollbar_capture_transition(
    before: Option<HitTarget>,
    after: Option<HitTarget>,
) -> bool {
    matches!(before, Some(HitTarget::Scrollbar { .. }))
        || matches!(after, Some(HitTarget::Scrollbar { .. }))
}

/// Compute the new [`AppFocus`] for a left-down click landing in `region`.
/// `has_transcript_content` is `false` when the transcript pane is empty
/// (we don't promote focus to a blank pane). Returns `None` to leave focus
/// untouched.
pub(crate) fn focus_for_region_click(
    region: HitRegion,
    has_transcript_content: bool,
) -> Option<AppFocus> {
    match region {
        HitRegion::Prompt => Some(AppFocus::Prompt),
        HitRegion::Transcript if has_transcript_content => Some(AppFocus::Content),
        _ => None,
    }
}

fn is_prompt_resize_handle(win: &crate::smelt_edit::Window) -> bool {
    win.config().prompt_resize_handle
}

fn projected_buf_breaks(buf: &crate::smelt_edit::Buffer) -> (Vec<usize>, Vec<usize>) {
    let lines = buf.lines();
    let mut soft = Vec::new();
    let mut hard = Vec::new();
    let mut pos = 0usize;

    for (row, line) in lines.iter().enumerate() {
        pos += line.len();
        if row + 1 == lines.len() {
            break;
        }
        if buf.decoration_at(row + 1).soft_wrapped {
            soft.push(pos);
        } else {
            hard.push(pos);
        }
        pos += 1;
    }

    (soft, hard)
}

#[derive(Clone, Copy)]
enum TranscriptScrollTarget {
    Main,
    SessionPreview(WinId),
}

struct TranscriptScrollInputCandidate {
    target: TranscriptScrollTarget,
    label: String,
    intent: TranscriptScrollIntent,
    window_scroll_before: RowIndex,
}

impl TuiApp {
    /// The window a click on `win` focuses instead of `win` itself.
    fn click_focus_of(&self, win: crate::smelt_edit::WinId) -> Option<crate::smelt_edit::WinId> {
        self.ui.win(win).and_then(|w| w.config().click_focus)
    }

    pub(crate) fn scroll_at_with_transcript_intent(
        &mut self,
        x: u16,
        y: u16,
        delta: isize,
        label: impl Into<String>,
    ) -> bool {
        if let Some(candidate) = self.transcript_window_at(x, y).and_then(|window| {
            self.transcript_scroll_target(window)
                .map(|target| TranscriptScrollInputCandidate {
                    target,
                    label: label.into(),
                    intent: TranscriptScrollIntent::UserDelta { rows: delta },
                    window_scroll_before: self
                        .ui
                        .win(window)
                        .map_or(0, |window| window.scroll_top()),
                })
        }) {
            return self.apply_transcript_scroll_input(candidate);
        }
        self.ui.scroll_at(x, y, delta)
    }

    pub(crate) fn tick_drag_autoscroll_with_transcript_intent(&mut self) -> bool {
        let Some((win, delta)) = self.ui.begin_drag_autoscroll_tick() else {
            return false;
        };
        if win != crate::app::TRANSCRIPT_WIN {
            return self.ui.tick_drag_autoscroll();
        }

        let candidate = TranscriptScrollInputCandidate {
            target: TranscriptScrollTarget::Main,
            label: "drag_autoscroll".to_string(),
            intent: TranscriptScrollIntent::UserDelta { rows: delta },
            window_scroll_before: self.transcript_scroll_top(),
        };
        if !self.transcript_drag_can_autoscroll(delta) {
            return false;
        }
        self.record_transcript_scroll_intent(
            candidate.label,
            candidate.intent,
            candidate.window_scroll_before,
        );
        true
    }

    /// Whether the transcript can scroll `delta` rows under a drag. The
    /// selection end follows the pointer once the projection scrolled.
    fn transcript_drag_can_autoscroll(&self, delta: isize) -> bool {
        let Some(win) = self.ui.win(crate::app::TRANSCRIPT_WIN) else {
            return false;
        };
        let Some(viewport) = win.viewport else {
            return false;
        };
        let state = win.document_view_state();
        let total_rows = state.materialized.total_rows;
        if !state.active || viewport.rect.height == 0 || total_rows == 0 || delta == 0 {
            return false;
        }
        let max_scroll = win.max_scroll_top(total_rows, viewport.rect.height);
        let scroll_top = win.scroll_top();
        (delta < 0 && scroll_top > 0) || (delta > 0 && scroll_top < max_scroll)
    }

    pub(crate) fn transcript_scroll_top(&self) -> RowIndex {
        self.ui
            .win(crate::app::TRANSCRIPT_WIN)
            .map(|win| win.scroll_top())
            .unwrap_or(0)
    }

    fn transcript_window_at(&self, x: u16, y: u16) -> Option<WinId> {
        match self.ui.hit_test(x, y)? {
            HitTarget::Window(win) | HitTarget::Scrollbar { owner: win } => Some(win),
            HitTarget::Paint(_) | HitTarget::Chrome { .. } => None,
        }
    }

    fn transcript_scroll_target(&self, window: WinId) -> Option<TranscriptScrollTarget> {
        if window == crate::app::TRANSCRIPT_WIN {
            Some(TranscriptScrollTarget::Main)
        } else if self.session_preview_is_attached_to(window) {
            Some(TranscriptScrollTarget::SessionPreview(window))
        } else {
            None
        }
    }

    fn transcript_wheel_input_candidate(
        &self,
        me: MouseEvent,
    ) -> Option<TranscriptScrollInputCandidate> {
        let rows = match me.kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => return None,
            _ => return None,
        };
        let window = self.transcript_window_at(me.column, me.row)?;
        Some(TranscriptScrollInputCandidate {
            target: self.transcript_scroll_target(window)?,
            label: match me.kind {
                MouseEventKind::ScrollUp => "wheel_up".to_string(),
                MouseEventKind::ScrollDown => "wheel_down".to_string(),
                _ => unreachable!(),
            },
            intent: TranscriptScrollIntent::UserDelta { rows },
            window_scroll_before: self.ui.win(window).map_or(0, |window| window.scroll_top()),
        })
    }

    fn transcript_scrollbar_input_candidate(
        &self,
        me: MouseEvent,
        cap_before: Option<HitTarget>,
    ) -> Option<TranscriptScrollInputCandidate> {
        let owner = match me.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                match self.ui.hit_test(me.column, me.row)? {
                    HitTarget::Scrollbar { owner } => owner,
                    _ => return None,
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match cap_before? {
                HitTarget::Scrollbar { owner } => owner,
                _ => return None,
            },
            _ => return None,
        };
        let target = self.transcript_scroll_target(owner)?;
        let window_scroll_before = self.ui.win(owner).map_or(0, |window| window.scroll_top());
        let intent = self
            .ui
            .scrollbar_pointer_fraction(owner, me.row)
            .map(
                |(numerator, denominator)| TranscriptScrollIntent::ScrollbarFraction {
                    numerator,
                    denominator,
                },
            )
            .unwrap_or(TranscriptScrollIntent::ApproximateRowSeek(
                window_scroll_before,
            ));
        Some(TranscriptScrollInputCandidate {
            target,
            label: "scrollbar".to_string(),
            intent,
            window_scroll_before,
        })
    }

    fn apply_transcript_scroll_input(&mut self, candidate: TranscriptScrollInputCandidate) -> bool {
        match candidate.target {
            TranscriptScrollTarget::Main => {
                self.record_transcript_scroll_intent(
                    candidate.label,
                    candidate.intent,
                    candidate.window_scroll_before,
                );
                true
            }
            TranscriptScrollTarget::SessionPreview(window) => {
                self.navigate_session_preview(window, candidate.intent)
            }
        }
    }

    // ── Mouse event dispatch ─────────────────────────────────────────────
    /// Move `me` from where the user sees it to the cell smelt laid out,
    /// through the `map_pointer` of every frame effect, top effect first.
    fn unmap_pointer(&mut self, mut me: MouseEvent) -> MouseEvent {
        let maps = self.paint_registry.pointer_maps();
        if maps.is_empty() {
            return me;
        }
        let size = self.ui.terminal_size();
        let lua = self.lua.execution();
        let mut at = (me.column, me.row);
        let mut failed = Vec::new();
        crate::lua::scope_app(self, || {
            for slot in &maps {
                let Some(map) = slot.map_pointer() else {
                    continue;
                };
                match crate::lua::paint::map_pointer(&lua, map, at, size) {
                    Ok(mapped) => at = mapped,
                    Err(error) => failed.push((slot.id, error)),
                }
            }
        });
        for (paint, error) in failed {
            self.fail_paint(paint, &error);
        }
        (me.column, me.row) = at;
        me
    }

    pub(crate) fn handle_mouse(&mut self, me: MouseEvent) -> EventOutcome {
        self.paint_timeline.pointer = Some((me.column, me.row));
        let me = self.unmap_pointer(me);
        if matches!(me.kind, MouseEventKind::Moved) {
            return self.handle_pointer_move(me);
        }
        if self.update_prompt_resize_drag(me) {
            return EventOutcome::Redraw;
        }
        // Border-title spans with an id act as buttons for the window they frame.
        if is_left_down(me.kind) {
            if let Some((win, title)) = self.ui.title_target_at(me.column, me.row) {
                self.fire_mouse_event(
                    win,
                    crate::smelt_edit::WinEvent::Press,
                    me,
                    None,
                    Some(title),
                );
                return EventOutcome::Redraw;
            }
        }

        if is_scroll_event(me.kind) {
            let event = crate::smelt_edit::WinEvent::Wheel;
            if let Some(HitTarget::Paint(paint)) = self.ui.hit_test(me.column, me.row) {
                let leaf = WinId(paint.0);
                if self.ui.has_win_event(leaf, event) {
                    self.fire_pointer_event(leaf, event, me, None);
                    return EventOutcome::Redraw;
                }
            }
        }

        // `Ui::dispatch_event` handles wheel-over-overlay, modal click-outside absorb,
        // and scrollbar drag. Virtualized transcript wheels become semantic intent
        // before generic windows can pan beyond their materialized backing range.
        let cap_before = self.ui.capture();
        let scroll_input = self
            .transcript_wheel_input_candidate(me)
            .or_else(|| self.transcript_scrollbar_input_candidate(me, cap_before));
        if is_scroll_event(me.kind)
            && matches!(
                scroll_input.as_ref().map(|input| &input.intent),
                Some(TranscriptScrollIntent::UserDelta { .. })
            )
        {
            if let Some(scroll_input) = scroll_input {
                self.apply_transcript_scroll_input(scroll_input);
            }
            self.pin_well_known_horizontal_scroll();
            return EventOutcome::Redraw;
        }
        let virtual_transcript_scrollbar = scroll_input.as_ref().is_some_and(|input| {
            matches!(
                &input.intent,
                TranscriptScrollIntent::ScrollbarFraction { .. }
                    | TranscriptScrollIntent::ApproximateRowSeek(_)
            )
        }) || match (me.kind, cap_before) {
            (MouseEventKind::Up(MouseButton::Left), Some(HitTarget::Scrollbar { owner })) => {
                self.transcript_scroll_target(owner).is_some()
            }
            _ => false,
        };
        if virtual_transcript_scrollbar
            && matches!(
                self.ui.dispatch_virtual_scrollbar_event(me),
                crate::smelt_edit::Status::Consumed
            )
        {
            if let Some(scroll_input) = scroll_input {
                self.apply_transcript_scroll_input(scroll_input);
            }
            return EventOutcome::Redraw;
        }
        if matches!(
            self.ui
                .dispatch_event(crate::smelt_edit::Event::Mouse(me), &mut |_, _, _| {}),
            crate::smelt_edit::Status::Consumed
        ) {
            let cap_after = self.ui.capture();
            let docked_resize = matches!(
                cap_before,
                Some(HitTarget::Chrome {
                    owner: ChromeOwner::Container(_),
                    ..
                })
            ) || matches!(
                cap_after,
                Some(HitTarget::Chrome {
                    owner: ChromeOwner::Container(_),
                    ..
                })
            );
            if let Some(scroll_input) = scroll_input {
                self.apply_transcript_scroll_input(scroll_input);
            }
            if is_scroll_event(me.kind) {
                self.pin_well_known_horizontal_scroll();
            }
            if docked_resize {
                self.refresh_main_layout();
                return EventOutcome::Redraw;
            }
            // Dragging a root divider changes the editor's wrapping width
            // without changing the terminal dimensions or the Lua tree.
            if let Some(HitTarget::Chrome {
                owner: ChromeOwner::Split(id),
                ..
            }) = cap_before
            {
                if matches!(me.kind, MouseEventKind::Drag(_))
                    && self
                        .ui
                        .layout_trees()
                        .next()
                        .is_some_and(|root| root.splits().any(|split| split.id() == id))
                {
                    self.lua.shared().request_layout_refresh();
                    return EventOutcome::Redraw;
                }
            }
            if is_scrollbar_capture_transition(cap_before, cap_after)
                || matches!(cap_before, Some(HitTarget::Chrome { .. }))
                || matches!(cap_after, Some(HitTarget::Chrome { .. }))
            {
                return EventOutcome::Redraw;
            }
            return if is_scroll_event(me.kind) {
                EventOutcome::Redraw
            } else {
                EventOutcome::Noop
            };
        }

        // Wheel scroll is handled generically by `Ui::dispatch_event` - when it
        // falls through here, the wheel didn't land on a scrollable leaf and is
        // safe to drop.
        if is_scroll_event(me.kind) {
            return EventOutcome::Noop;
        }

        // Region-based focus promotion on Down: the prompt block (top bar +
        // input + bottom bar) is one focus unit, and the transcript pane is
        // another. Doing this BEFORE per-window dispatch means click handlers
        // on individual leaves don't have to know about app-level focus, and
        // visually-grouped chrome (prompt's top/bottom bars) inherits the
        // input's focus naturally.
        //
        // Skip promotion when an overlay covers the point - overlays paint above
        // splits, so clicking a pill / notification / picker should not shift
        // app_focus to the underlying pane even when the overlay leaf is not
        // focusable or selectable.
        if is_left_down(me.kind) && self.ui.active_modal().is_none() {
            let hit_target = self.ui.hit_test(me.column, me.row);
            let hits_overlay = hit_target.is_some_and(|ht| match ht {
                HitTarget::Window(w) => self.ui.overlay_for_leaf(w).is_some(),
                HitTarget::Paint(p) => self.ui.overlay_for_paint(p).is_some(),
                HitTarget::Chrome { .. } => true,
                _ => false,
            });
            if let Some(input) = self.ui.focus() {
                if let Some(popup) = self.ui.overlay_for_input(input) {
                    let inside = matches!(hit_target, Some(HitTarget::Window(w)) if w == input)
                        || self
                            .ui
                            .resolved_overlay_rect(popup)
                            .is_some_and(|r| r.contains(me.column, me.row));
                    if !inside {
                        self.dismiss_overlay(popup);
                    }
                }
            }
            if !hits_overlay {
                let region = self.layout.hit_test(me.column, me.row);
                let has_content = self.has_transcript_content();
                if let Some(focus) = focus_for_region_click(region, has_content) {
                    self.app_focus = focus;
                    if self.ui.focused_overlay().is_none() {
                        self.ui.set_focus(focus.win());
                    }
                }
                let click_focus = hit_target.and_then(|ht| match ht {
                    HitTarget::Window(w) => self.click_focus_of(w),
                    _ => None,
                });
                if let Some(target) = click_focus {
                    self.focus_window(target);
                }
            }
        }

        // `Ui::resolve_split_mouse` handles hit-test, click-count, and HitTarget capture
        // so drags stay on the originating window even if the pointer drifts.
        let now = self.core.clock.instant_now();
        if let Some((target, count)) = self.ui.resolve_split_mouse(me, now) {
            let is_down = is_left_down(me.kind);
            let is_up = matches!(me.kind, MouseEventKind::Up(MouseButton::Left));
            let is_drag = matches!(me.kind, MouseEventKind::Drag(MouseButton::Left));
            // Fire Press/Release/Drag on the captured leaf with leaf-relative coords.
            // Built-in transcript / input / list handling below still runs - pointer
            // events are purely additive for Lua subscribers.
            let pointer_event = if is_down {
                Some(crate::smelt_edit::WinEvent::Press)
            } else if is_up {
                Some(crate::smelt_edit::WinEvent::Release)
            } else if is_drag {
                Some(crate::smelt_edit::WinEvent::Drag)
            } else {
                None
            };
            if let (Some(ev), Some(leaf)) = (pointer_event, Self::pointer_leaf(target)) {
                self.fire_pointer_event(leaf, ev, me, is_down.then_some(count));
            }
            let HitTarget::Window(win) = target else {
                return EventOutcome::Redraw;
            };
            if win == crate::app::PROMPT_WIN {
                if is_down && self.ui.active_modal().is_none() {
                    self.ui.set_focus(win);
                }
                self.handle_prompt_mouse(me, count);
            } else if win == crate::app::TRANSCRIPT_WIN {
                // Empty transcript: don't start a drag-select on the void.
                if is_down && !self.has_transcript_content() {
                    return EventOutcome::Noop;
                }
                if is_down && self.ui.active_modal().is_none() {
                    self.ui.set_focus(win);
                }
                if (is_down || is_drag)
                    && self.ui.win(win).is_some_and(|win| win.is_following_tail())
                {
                    if let Some(win) = self.ui.win_mut(win) {
                        win.pin_current_scroll();
                    }
                }
                if is_down && me.modifiers.contains(KeyModifiers::CONTROL) {
                    if let Some(pos) = self.document_view_position_at_mouse_for_win(win, me) {
                        if let Some(action) = self.document_action_at(win, pos) {
                            self.dispatch_span_action(action);
                            return EventOutcome::Redraw;
                        }
                    }
                }
                let yank = self
                    .handle_document_view_mouse_for_win(win, me, count, now)
                    .1;
                if is_up {
                    if let Some(out) = yank {
                        self.yank_to_clipboard(out);
                    }
                }
            } else if self
                .ui
                .win(win)
                .is_some_and(|w| w.supports_text_selection())
            {
                if is_down && self.ui.active_modal().is_none() {
                    if let Some(target) = self.click_focus_of(win) {
                        self.focus_window(target);
                    }
                }
                // Generic selectable leaf: notifications, dialog bodies, future popups.
                // On Down, promote keyboard focus to this leaf if it's focusable -
                // overlays with multiple leaves (e.g. side-by-side panes) need click
                // to follow keyboard focus, not just the first leaf the overlay opened.
                // A non-focusable selectable leaf must not steal app_focus.
                let list_row = self
                    .ui
                    .win(win)
                    .filter(|w| w.surface().is_list())
                    .map(|w| w.cursor_abs_row());
                let (status, yank) = if self.win_uses_document_view(win) {
                    self.handle_document_view_mouse_for_win(win, me, count, now)
                } else {
                    self.handle_selectable_leaf_mouse(win, me, count)
                };
                if let Some(before) = list_row {
                    self.notify_list_selection(win, before);
                }
                if matches!(status, crate::smelt_edit::Status::Ignored) {
                    let is_resize_handle = self.ui.win(win).is_some_and(is_prompt_resize_handle);
                    if is_down && is_resize_handle && self.ui.active_modal().is_none() {
                        if self.handle_prompt_resize_click(me) {
                            return EventOutcome::Redraw;
                        }
                        self.start_prompt_resize_drag(me);
                        return EventOutcome::Redraw;
                    }
                    if is_down {
                        self.ui.cancel_pointer_interaction();
                    }
                    return if self.click_focus_of(win).is_some() {
                        EventOutcome::Redraw
                    } else {
                        EventOutcome::Noop
                    };
                }
                if is_down
                    && self
                        .ui
                        .win(win)
                        .is_some_and(|w| w.accepts_focus() && w.config().click_focus.is_none())
                {
                    self.ui.set_focus(win);
                }
                if is_up {
                    if let Some(out) = yank {
                        self.yank_to_clipboard(out);
                    }
                }
            } else if is_down {
                if let Some(target) = self
                    .click_focus_of(win)
                    .filter(|_| self.ui.active_modal().is_none())
                {
                    self.focus_window(target);
                    self.ui.cancel_pointer_interaction();
                    return EventOutcome::Redraw;
                }
                self.ui.cancel_pointer_interaction();
                return EventOutcome::Noop;
            }
            return EventOutcome::Redraw;
        }

        EventOutcome::Noop
    }

    fn update_prompt_resize_drag(&mut self, me: MouseEvent) -> bool {
        if self.prompt.resize_drag().is_none() {
            return false;
        }
        match me.kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                let term_height = self.ui.terminal_size().1;
                self.prompt.resize_drag_to(me.row, term_height);
                self.publish_prompt_resize_state();
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.prompt.finish_resize_drag();
                self.publish_prompt_resize_state();
                true
            }
            _ => true,
        }
    }

    fn handle_prompt_resize_click(&mut self, me: MouseEvent) -> bool {
        let now = self.core.clock.instant_now();
        let reset = self.prompt.register_resize_click(me.column, me.row, now);
        if reset {
            self.publish_prompt_resize_state();
        }
        reset
    }

    fn start_prompt_resize_drag(&mut self, me: MouseEvent) {
        self.prompt
            .start_resize_drag(me.row, self.layout.prompt.height);
        self.publish_prompt_resize_state();
        self.app_focus = AppFocus::Prompt;
        self.ui.set_focus(crate::app::PROMPT_WIN);
        self.ui.cancel_pointer_interaction();
    }

    fn pin_well_known_horizontal_scroll(&mut self) {
        for win_id in [crate::app::PROMPT_WIN, crate::app::TRANSCRIPT_WIN] {
            if let Some(win) = self.ui.win_mut(win_id) {
                win.scroll_left = 0;
            }
        }
    }

    /// The layout leaf a hit lands on: a window or a paint leaf.
    fn pointer_leaf(target: HitTarget) -> Option<WinId> {
        match target {
            HitTarget::Window(win) => Some(win),
            HitTarget::Paint(paint) => Some(WinId(paint.0)),
            HitTarget::Scrollbar { .. } | HitTarget::Chrome { .. } => None,
        }
    }

    /// Fire a pointer `WinEvent` on `leaf` with leaf-relative cell coords.
    /// Coords fall back to the screen position when the leaf has no live rect
    /// (the event landed during a hit-test stale frame).
    fn fire_pointer_event(
        &mut self,
        leaf: WinId,
        event: crate::smelt_edit::WinEvent,
        me: MouseEvent,
        clicks: Option<u8>,
    ) {
        self.fire_mouse_event(leaf, event, me, clicks, None);
    }

    fn fire_mouse_event(
        &mut self,
        leaf: WinId,
        event: crate::smelt_edit::WinEvent,
        me: MouseEvent,
        clicks: Option<u8>,
        title: Option<std::sync::Arc<str>>,
    ) {
        let button = match me.kind {
            MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left) => Some(crate::smelt_edit::MouseButton::Left),
            _ => None,
        };
        let wheel = match me.kind {
            MouseEventKind::ScrollUp => Some((0, -1)),
            MouseEventKind::ScrollDown => Some((0, 1)),
            MouseEventKind::ScrollLeft => Some((-1, 0)),
            MouseEventKind::ScrollRight => Some((1, 0)),
            _ => None,
        };
        let rect = self
            .ui
            .win(leaf)
            .and_then(|w| w.viewport)
            .map(|v| v.rect)
            .or_else(|| self.ui.paint_rect(crate::smelt_edit::PaintId::from(leaf)));
        let origin = rect.map_or((0, 0), |rect| (rect.x, rect.y));
        self.ui.fire_win_event(
            leaf,
            event,
            crate::smelt_edit::Payload::Mouse {
                x: i32::from(me.column) - i32::from(origin.0),
                y: i32::from(me.row) - i32::from(origin.1),
                button,
                clicks,
                wheel,
                ctrl: me
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL),
                title,
            },
            &mut self.lua.ui_callback(),
        );
    }

    /// Whether the event loop should paint after `ev`. Pointer motion nothing
    /// listens to only records the position, so it never costs a frame.
    pub(crate) fn event_needs_frame(&self, ev: &crossterm::event::Event) -> bool {
        let motion = matches!(
            ev,
            crossterm::event::Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                ..
            })
        );
        !motion || self.wants_pointer_motion()
    }

    /// Whether plain pointer motion matters to anything: a hover listener on
    /// some leaf, or a paint that tracks the pointer. Both are opt-in.
    fn wants_pointer_motion(&self) -> bool {
        use crate::smelt_edit::WinEvent;
        self.paint_registry.tracks_pointer()
            || [
                WinEvent::PointerEnter,
                WinEvent::PointerLeave,
                WinEvent::PointerMove,
            ]
            .into_iter()
            .any(|event| self.ui.listens_for(event))
    }

    /// Pointer motion with no button held: fire hover events and repaint
    /// pointer-tracking paints.
    fn handle_pointer_move(&mut self, me: MouseEvent) -> EventOutcome {
        use crate::smelt_edit::WinEvent;
        if !self.wants_pointer_motion() {
            return EventOutcome::Noop;
        }
        let target = self
            .ui
            .hit_test(me.column, me.row)
            .and_then(Self::pointer_leaf);
        if target != self.hovered_leaf {
            if let Some(previous) = self.hovered_leaf.take() {
                self.fire_pointer_event(previous, WinEvent::PointerLeave, me, None);
            }
            if let Some(next) = target {
                self.fire_pointer_event(next, WinEvent::PointerEnter, me, None);
            }
            self.hovered_leaf = target;
        }
        if let Some(leaf) = target {
            self.fire_pointer_event(leaf, WinEvent::PointerMove, me, None);
        }
        EventOutcome::Redraw
    }

    pub(crate) fn yank_to_clipboard(&mut self, out: crate::smelt_edit::CopyOutput) {
        if out.clipboard.is_empty() && out.kill_ring.is_empty() {
            return;
        }
        if !out.clipboard.is_empty() && self.core.clipboard.write(&out.clipboard).is_ok() {
            self.core
                .clipboard
                .kill_ring
                .record_clipboard_write(out.clipboard);
        }
        if !out.kill_ring.is_empty() {
            self.core
                .clipboard
                .kill_ring
                .set_with_linewise(out.kill_ring, false);
        }
    }

    /// Drive a prompt mouse event through `Window::handle_mouse`. On `Up` with
    /// a non-empty selection, route the yanked range through `buf.copy_range`
    /// (the prompt's `BufferCopy` expands `\u{FFFC}` markers to `[label]` for
    /// the system clipboard while keeping raw markers in the kill ring for
    /// vim paste-back).
    fn handle_prompt_mouse(&mut self, me: MouseEvent, click_count: u8) {
        let Some(vp) = crate::smelt_edit::UiHost::viewport_for(self, crate::app::PROMPT_WIN) else {
            return;
        };
        let usable = vp.content_width as usize;
        let hard = {
            let Some(buf_id) = self.ui.win(crate::app::PROMPT_WIN).map(|win| win.buf) else {
                return;
            };
            let Some(buf) = self.ui.buf(buf_id) else {
                return;
            };
            crate::smelt_edit::hard_breaks_for_text(buf.source())
        };
        let soft = Vec::new();
        let yank = {
            let (win, buf) = self
                .ui
                .win_and_buf_mut(crate::app::PROMPT_WIN, crate::app::PROMPT_EDIT_BUF);
            let buf = buf.expect("prompt edit buffer");
            let win = win.expect("prompt window");
            buf.ensure_rendered_at(usable as u16);
            let mouse_ctx = crate::smelt_edit::MouseCtx {
                soft_breaks: &soft,
                hard_breaks: &hard,
                viewport: vp,
                click_count,
            };
            let (_, range) = win.handle_mouse(buf, me, mouse_ctx);
            range.map(|(s, e)| (s, e, buf.copy_range(s..e)))
        };
        if let Some((start, end, out)) = yank {
            if !out.is_empty() {
                self.yank_to_clipboard(out);
                let now = self.core.clock.instant_now();
                if let Some(win) = self.ui.win_mut(crate::app::PROMPT_WIN) {
                    win.set_byte_yank_flash(start..end, now);
                }
            }
        }
    }

    /// Report a list row a click selected.
    fn notify_list_selection(&mut self, win: WinId, before: RowIndex) {
        let Some(row) = self.ui.win(win).map(|w| w.cursor_abs_row()) else {
            return;
        };
        if row != before {
            crate::lua::ui_ops::fire_selection_changed(self, win, row);
        }
    }

    /// Generic selectable-leaf path used by notifications, dialog bodies, and any other
    /// leaf that supports text selection. Edit/window owns chrome-hit policy;
    /// this host path only dispatches the event and applies copied text on `Up`.
    fn handle_selectable_leaf_mouse(
        &mut self,
        win: crate::smelt_edit::WinId,
        me: MouseEvent,
        click_count: u8,
    ) -> (
        crate::smelt_edit::Status,
        Option<crate::smelt_edit::CopyOutput>,
    ) {
        let Some(viewport) = crate::smelt_edit::UiHost::viewport_for(self, win) else {
            return (crate::smelt_edit::Status::Ignored, None);
        };
        let Some(buf_id) = self.ui.win(win).map(|w| w.buf) else {
            return (crate::smelt_edit::Status::Ignored, None);
        };
        let (soft, hard) = self
            .ui
            .buf(buf_id)
            .map(projected_buf_breaks)
            .unwrap_or_default();
        let (status, range) = {
            let mouse_ctx = crate::smelt_edit::MouseCtx {
                soft_breaks: &soft,
                hard_breaks: &hard,
                viewport,
                click_count,
            };
            let (win_mut, buf_mut) = self.ui.win_and_buf_mut(win, buf_id);
            match (win_mut, buf_mut) {
                (Some(win_mut), Some(buf_mut)) => win_mut.handle_mouse(buf_mut, me, mouse_ctx),
                _ => return (crate::smelt_edit::Status::Ignored, None),
            }
        };
        let Some(range) = range else {
            return (status, None);
        };
        let Some(buf) = self.ui.buf(buf_id) else {
            return (status, None);
        };
        let text = smelt_buffer::copy::copy_byte_range(buf, range.0, range.1);
        let now = self.core.clock.instant_now();
        if let Some(win) = self.ui.win_mut(win) {
            win.set_byte_yank_flash(range.0..range.1, now);
        }
        let out = crate::smelt_edit::CopyOutput::same(text);
        let out = if out.is_empty() { None } else { Some(out) };
        (status, out)
    }

    /// Drive a transcript-pane mouse event through `Window::handle_mouse`.
    /// On `MouseUp`, returns the yanked range as `CopyOutput` via `Buffer::copy_range` -
    /// the transcript's `BufferCopy` impl walks the latest snapshot so `copy_as`
    /// substitutions, soft-wrap merging, and non-selectable cells are honored.
    #[cfg(test)]
    fn handle_content_mouse(
        &mut self,
        me: MouseEvent,
        click_count: u8,
    ) -> Option<crate::smelt_edit::CopyOutput> {
        let viewport = crate::smelt_edit::UiHost::viewport_for(self, crate::app::TRANSCRIPT_WIN)?;
        let win_id = self.well_known.transcript;
        let buf_id = self.transcript_win().buf;
        let needs_breaks = match me.kind {
            MouseEventKind::Down(_) => click_count >= 2,
            MouseEventKind::Drag(_) => {
                let w = self.transcript_win();
                w.has_drag_anchor()
            }
            _ => false,
        };
        let (has_rows, soft, hard) = {
            let buf = self.ui.buf(buf_id)?;
            let has_rows = !buf.lines().is_empty();
            let (soft, hard) = if needs_breaks {
                projected_buf_breaks(buf)
            } else {
                (Vec::new(), Vec::new())
            };
            (has_rows, soft, hard)
        };
        if !has_rows {
            return None;
        }

        if matches!(me.kind, MouseEventKind::Down(MouseButton::Left))
            && me.modifiers.contains(KeyModifiers::CONTROL)
        {
            let pos = {
                let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
                win.expect("transcript window")
                    .viewer_doc_pos_at_mouse(buf?, me)
            }?;
            let action = self.document_action_at(win_id, pos);
            if let Some(action) = action {
                self.dispatch_span_action(action);
                return None;
            }
        }

        if self.transcript_win().has_materialized_rows() {
            let now = self.core.clock.instant_now();
            let range = {
                let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
                let (_, range) =
                    win.expect("transcript window")
                        .handle_row_mouse(buf?, me, click_count, now);
                range?
            };
            let out =
                self.copy_document_rows(win_id, crate::smelt_edit::RowsCopy::selection(range))?;
            return if out.clipboard.is_empty() && out.kill_ring.is_empty() {
                None
            } else {
                Some(out)
            };
        }

        // Breaks only matter for word/line selection and word/line-anchored drags.
        // They must come from the same projected buffer that mouse selection reads;
        // rematerializing full transcript breaks can describe a different generation
        // and produce stale byte offsets.

        let range = {
            let mouse_ctx = crate::smelt_edit::MouseCtx {
                soft_breaks: &soft,
                hard_breaks: &hard,
                viewport,
                click_count,
            };
            let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
            let (_, range) = win
                .expect("transcript window")
                .handle_mouse(buf?, me, mouse_ctx);
            range?
        };
        let buf = self.ui.buf(buf_id)?;
        let out = buf.copy_range(range.0..range.1);
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smelt_edit::HitTarget;

    fn ev(kind: MouseEventKind) -> MouseEventKind {
        kind
    }

    // ── is_scroll_event ──────────────────────────────────────────────────

    #[test]
    fn is_scroll_event_matches_only_wheel_events() {
        for kind in [
            MouseEventKind::ScrollUp,
            MouseEventKind::ScrollDown,
            MouseEventKind::ScrollLeft,
            MouseEventKind::ScrollRight,
        ] {
            assert!(is_scroll_event(ev(kind)));
        }
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Moved,
        ] {
            assert!(!is_scroll_event(ev(kind)));
        }
    }

    // ── is_left_down ─────────────────────────────────────────────────────

    #[test]
    fn is_left_down_matches_left_button_press_only() {
        assert!(is_left_down(MouseEventKind::Down(MouseButton::Left)));
        assert!(!is_left_down(MouseEventKind::Up(MouseButton::Left)));
        assert!(!is_left_down(MouseEventKind::Down(MouseButton::Right)));
        assert!(!is_left_down(MouseEventKind::Down(MouseButton::Middle)));
        assert!(!is_left_down(MouseEventKind::Drag(MouseButton::Left)));
    }

    // ── is_scrollbar_capture_transition ─────────────────────────────────

    fn other_win() -> WinId {
        WinId(9999)
    }

    #[test]
    fn scrollbar_transition_detects_capture_before_or_after_dispatch() {
        let captured = Some(HitTarget::Scrollbar { owner: other_win() });
        assert!(!is_scrollbar_capture_transition(None, None));
        // `Up` clears capture during dispatch.
        assert!(is_scrollbar_capture_transition(captured, None));
        // `Down` establishes capture during dispatch.
        assert!(is_scrollbar_capture_transition(None, captured));
    }

    // ── focus_for_region_click ───────────────────────────────────────────

    #[test]
    fn region_click_focus_follows_region_and_content() {
        let focus = |region, has_content| focus_for_region_click(region, has_content);
        assert_eq!(focus(HitRegion::Prompt, true), Some(AppFocus::Prompt));
        assert_eq!(focus(HitRegion::Prompt, false), Some(AppFocus::Prompt));
        assert_eq!(focus(HitRegion::Transcript, true), Some(AppFocus::Content));
        // No content means there's nothing to focus into.
        assert_eq!(focus(HitRegion::Transcript, false), None);
        assert_eq!(focus(HitRegion::Outside, true), None);
    }

    fn left_down(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: y,
            column: x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn left_drag(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            row: y,
            column: x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn left_up(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            row: y,
            column: x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn app_with_seeded_prompt_top_bar() -> crate::app::TuiApp {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.push_block(smelt_core::Block::Text {
            content: "content focus target".into(),
        });
        app.app_focus = AppFocus::Content;
        app.ui.set_focus(crate::app::TRANSCRIPT_WIN);
        app.render_normal_to(&mut std::io::sink());

        let top = app
            .ui
            .named_win("smelt.prompt.top")
            .expect("prompt top bar window");
        app.ui.set_terminal_size(20, 3);
        app.ui.set_layout(crate::smelt_edit::LayoutTree::vbox(vec![
            (
                crate::smelt_edit::Constraint::Length(1),
                crate::smelt_edit::LayoutTree::leaf(top),
            ),
            (
                crate::smelt_edit::Constraint::Fill,
                crate::smelt_edit::LayoutTree::leaf(crate::app::TRANSCRIPT_WIN),
            ),
            (
                crate::smelt_edit::Constraint::Length(1),
                crate::smelt_edit::LayoutTree::leaf(crate::app::PROMPT_WIN),
            ),
        ]));
        let vp = crate::smelt_edit::WindowViewport::new(
            crate::smelt_edit::Rect::new(0, 0, 20, 1),
            20,
            1,
            0,
            None,
        );
        let buf_id = app
            .ui
            .buf_create(crate::smelt_edit::BufCreateOpts::default());
        {
            let buf = app.ui.buf_mut(buf_id).expect("top bar buf");
            buf.set_all_lines(vec!["abc----xyz".into()]);
            buf.add_highlight_group_with_meta(
                0,
                3,
                7,
                smelt_core::theme::intern("Normal"),
                smelt_core::buffer::SpanMeta::unselectable(),
            );
        }
        {
            let win = app.ui.win_mut(top).expect("top bar win");
            win.buf = buf_id;
            win.viewport = Some(vp);
            win.configure(|c| c.surface = crate::smelt_edit::WindowSurface::selectable_text());
        }
        app.ui.set_focus(crate::app::TRANSCRIPT_WIN);
        app
    }

    #[test]
    fn paint_leaf_press_keeps_capture_until_release() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.ui.set_terminal_size(20, 10);
        let (paint, _) = app.paint_registry.register(
            1,
            Some("test.paint_leaf_mouse".into()),
            crate::lua::paint::PaintOptions::default(),
        );
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let events = events.clone();
            app.ui.leaf_on_event(
                paint,
                crate::smelt_edit::WinEvent::Press,
                crate::smelt_edit::Callback::Rust(Box::new(move |_| {
                    events.borrow_mut().push("press");
                    crate::smelt_edit::CallbackResult::Consumed
                })),
            );
        }
        {
            let events = events.clone();
            app.ui.leaf_on_event(
                paint,
                crate::smelt_edit::WinEvent::Release,
                crate::smelt_edit::Callback::Rust(Box::new(move |_| {
                    events.borrow_mut().push("release");
                    crate::smelt_edit::CallbackResult::Consumed
                })),
            );
        }
        app.ui.overlay_open(
            crate::smelt_edit::Overlay::new(
                crate::smelt_edit::LayoutTree::leaf(paint),
                crate::smelt_edit::Anchor::ScreenCenter,
            )
            .with_size((4, 2)),
        );
        let rect = app.ui.paint_rect(paint).expect("paint leaf rect");

        app.handle_mouse(left_down(rect.x, rect.y));
        assert_eq!(app.ui.capture(), Some(HitTarget::Paint(paint)));
        app.handle_mouse(left_up(rect.x + rect.width + 1, rect.y + rect.height + 1));

        assert_eq!(app.ui.capture(), None);
        assert_eq!(&*events.borrow(), &["press", "release"]);
    }

    #[test]
    fn prompt_top_bar_chrome_click_focuses_prompt_without_selecting() {
        let mut app = app_with_seeded_prompt_top_bar();
        let down = left_down(4, 0);

        app.handle_mouse(down);

        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert_eq!(app.ui.focus(), Some(crate::app::PROMPT_WIN));
        assert_eq!(app.ui.capture(), None);
        assert!(app.core.clipboard.kill_ring.current().text().is_empty());
    }

    #[test]
    fn prompt_top_bar_selectable_text_drag_copies_and_focuses_prompt() {
        let mut app = app_with_seeded_prompt_top_bar();

        let top = app
            .ui
            .named_win("smelt.prompt.top")
            .expect("prompt top bar window");
        let viewport =
            crate::smelt_edit::UiHost::viewport_for(&app, top).expect("prompt top bar viewport");
        let win = app.ui.win(top).expect("prompt top bar window");
        let buf = app.ui.buf(win.buf).expect("prompt top bar buffer");
        let hit = win.text_hit_at_mouse(buf, left_down(0, 0), viewport);
        assert!(
            hit.is_selectable(),
            "top bar text hit was {hit:?}, highlights were {:?}",
            buf.highlights_at(0)
        );
        app.handle_mouse(left_down(0, 0));
        assert_eq!(app.ui.capture(), Some(HitTarget::Window(top)));
        app.handle_mouse(left_drag(3, 0));
        assert!(app.ui.win(top).is_some_and(|win| win
            .selection_range(app.ui.buf(win.buf).expect("top bar buffer"))
            .is_some()));
        app.handle_mouse(left_up(3, 0));

        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert_eq!(app.ui.focus(), Some(crate::app::PROMPT_WIN));
        assert_eq!(app.prompt.manual_prompt_rows_for_harness(), None);
        assert_eq!(app.core.clipboard.kill_ring.current().text(), "abc");
    }

    fn prompt_resize_handle_cell(app: &mut crate::app::TuiApp) -> (u16, u16) {
        app.render_normal_to(&mut std::io::sink());
        let top = app
            .ui
            .named_win("smelt.prompt.top")
            .expect("prompt top bar window");
        let vp = app
            .ui
            .win(top)
            .and_then(|w| w.viewport)
            .expect("prompt top viewport");
        let width = vp.content_width.clamp(1, 8);
        let buf_id = app.ui.win(top).expect("top bar win").buf;
        {
            let buf = app.ui.buf_mut(buf_id).expect("top bar buf");
            buf.set_all_lines(vec!["─".repeat(width as usize)]);
            buf.add_highlight_group_with_meta(
                0,
                0,
                width,
                smelt_core::theme::intern("SmeltSeparator"),
                smelt_core::buffer::SpanMeta::unselectable(),
            );
        }
        (vp.rect.y, vp.rect.x)
    }

    #[test]
    fn prompt_top_chrome_drag_grows_manual_prompt_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        let (row, col) = prompt_resize_handle_cell(&mut app);
        let start_rows = app.prompt.prompt_rows_for_harness();

        app.handle_mouse(left_down(col, row));
        assert_eq!(
            app.core.signals.get::<bool>("prompt_resize_active"),
            Some(true)
        );
        app.handle_mouse(left_drag(col, row.saturating_sub(2)));
        app.handle_mouse(left_up(col, row.saturating_sub(2)));
        assert_eq!(
            app.core.signals.get::<bool>("prompt_resize_active"),
            Some(false)
        );
        app.render_normal_to(&mut std::io::sink());

        let expected = (start_rows + 2).min(crate::app::PromptHeightState::max_manual_rows(
            app.ui.terminal_size().1,
        ));
        assert_eq!(app.prompt.manual_prompt_rows_for_harness(), Some(expected));
        assert_eq!(app.prompt.prompt_rows_for_harness(), expected);
        assert_eq!(app.prompt_win().viewport.unwrap().rect.height, expected);
    }

    #[test]
    fn prompt_top_chrome_drag_shrinks_manual_prompt_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.prompt.set_manual_prompt_rows_for_harness(Some(4));
        let (row, col) = prompt_resize_handle_cell(&mut app);

        app.handle_mouse(left_down(col, row));
        app.handle_mouse(left_drag(col, row + 2));
        app.handle_mouse(left_up(col, row + 2));
        app.render_normal_to(&mut std::io::sink());

        assert_eq!(app.prompt.manual_prompt_rows_for_harness(), Some(2));
        assert_eq!(app.prompt.prompt_rows_for_harness(), 2);
        assert_eq!(app.prompt_win().viewport.unwrap().rect.height, 2);
    }

    #[test]
    fn prompt_manual_resize_can_exceed_auto_height_cap() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.ui.set_terminal_size(30, 20);
        app.prompt.set_manual_prompt_rows_for_harness(Some(13));

        app.render_normal_to(&mut std::io::sink());

        assert_eq!(crate::app::PromptHeightState::max_auto_rows(20), 10);
        assert_eq!(crate::app::PromptHeightState::max_manual_rows(20), 14);
        assert_eq!(app.prompt.prompt_rows_for_harness(), 13);
        assert_eq!(app.prompt_win().viewport.unwrap().rect.height, 13);
    }

    #[test]
    fn prompt_auto_height_uses_half_screen_cap() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.ui.set_terminal_size(20, 12);
        app.set_placeholder(
            crate::app::PROMPT_WIN,
            "this prediction is deliberately long enough to need far more than six wrapped rows in a narrow prompt input viewport".into(),
        );

        app.render_normal_to(&mut std::io::sink());

        assert_eq!(app.prompt.prompt_rows_for_harness(), 6);
        assert_eq!(app.prompt_win().viewport.unwrap().rect.height, 6);
    }

    #[test]
    fn prompt_resize_handle_double_click_resets_to_auto_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.prompt.set_manual_prompt_rows_for_harness(Some(4));
        let (row, col) = prompt_resize_handle_cell(&mut app);

        app.handle_mouse(left_down(col, row));
        app.handle_mouse(left_up(col, row));
        app.handle_mouse(left_down(col, row));
        app.handle_mouse(left_up(col, row));

        assert_eq!(app.prompt.manual_prompt_rows_for_harness(), None);
    }

    #[test]
    fn prompt_resize_drag_to_minimum_resets_to_auto_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.ui.set_terminal_size(20, 16);
        app.prompt.set_manual_prompt_rows_for_harness(Some(4));
        app.set_placeholder(
            crate::app::PROMPT_WIN,
            "this prediction is long enough to wrap across several prompt rows".into(),
        );
        let (row, col) = prompt_resize_handle_cell(&mut app);

        app.handle_mouse(left_down(col, row));
        app.handle_mouse(left_drag(col, row + 20));
        app.handle_mouse(left_up(col, row + 20));
        app.render_normal_to(&mut std::io::sink());

        assert_eq!(app.prompt.manual_prompt_rows_for_harness(), None);
        assert!(app.prompt.prompt_rows_for_harness() > 1);
    }

    #[test]
    fn manual_prompt_rows_are_exact_even_when_prompt_content_overflows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.prompt.set_manual_prompt_rows_for_harness(Some(1));
        app.ui
            .buf_mut(crate::app::PROMPT_EDIT_BUF)
            .expect("prompt buf")
            .set_source("one\ntwo\nthree".into());

        app.render_normal_to(&mut std::io::sink());

        let viewport = app.prompt_win().viewport.expect("prompt viewport");
        assert_eq!(app.prompt.prompt_rows_for_harness(), 1);
        assert_eq!(viewport.rect.height, 1);
        assert!(
            viewport.total_rows > viewport.rect.height as crate::smelt_edit::RowIndex,
            "manual height should create a scrollable prompt viewport when content overflows"
        );
    }

    #[test]
    fn prompt_placeholder_wraps_into_auto_prompt_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.ui.set_terminal_size(20, 16);
        app.set_placeholder(
            crate::app::PROMPT_WIN,
            "this prediction is long enough to wrap across several prompt rows".into(),
        );

        app.render_normal_to(&mut std::io::sink());

        let viewport = app.prompt_win().viewport.expect("prompt viewport");
        assert!(app.prompt.prompt_rows_for_harness() > 1);
        assert_eq!(viewport.rect.height, app.prompt.prompt_rows_for_harness());
        assert!(viewport.total_rows > 1);
    }

    #[test]
    fn prompt_placeholder_respects_manual_prompt_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.ui.set_terminal_size(20, 16);
        app.prompt.set_manual_prompt_rows_for_harness(Some(1));
        app.set_placeholder(
            crate::app::PROMPT_WIN,
            "this prediction is long enough to wrap across several prompt rows".into(),
        );

        app.render_normal_to(&mut std::io::sink());

        let viewport = app.prompt_win().viewport.expect("prompt viewport");
        assert_eq!(app.prompt.prompt_rows_for_harness(), 1);
        assert_eq!(viewport.rect.height, 1);
        assert!(viewport.total_rows > 1);
    }

    #[test]
    fn prompt_bottom_bar_click_focuses_prompt() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        app.push_block(smelt_core::Block::Text {
            content: "content focus target".into(),
        });
        app.app_focus = AppFocus::Content;
        app.ui.set_focus(crate::app::TRANSCRIPT_WIN);
        app.render_normal_to(&mut std::io::sink());

        let bottom = app
            .ui
            .named_win("smelt.prompt.bottom")
            .expect("prompt bottom bar window");
        let vp = app
            .ui
            .win(bottom)
            .and_then(|w| w.viewport)
            .expect("bottom bar viewport");
        let down = left_down(vp.rect.x, vp.rect.y);

        app.handle_mouse(down);

        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert_eq!(app.ui.focus(), Some(crate::app::PROMPT_WIN));
        assert_eq!(app.ui.capture(), None);
        assert!(app.core.clipboard.kill_ring.current().text().is_empty());
    }

    #[test]
    fn transcript_click_after_tail_render_lands_on_clicked_screen_row() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let rendered_rows = app.ui.buf(app.transcript_win().buf).unwrap().lines();
        assert!(rendered_rows.iter().any(|line| line == "line 99"));
        assert!(
            !rendered_rows.iter().any(|line| line == "line 0"),
            "tail render should materialize a bounded visible slice, not the full transcript"
        );

        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        let click_row = vp.rect.y.saturating_add(3);
        let click_col = vp.rect.x;
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: click_row,
            column: click_col,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        };

        app.handle_mouse(down);
        app.render_normal_to(&mut std::io::sink());
        app.handle_mouse(up);

        let win = app.transcript_win();
        assert_eq!(
            win.cursor_screen_row(vp.rect.height),
            Some(click_row - vp.rect.y),
            "scroll_top={} local_scroll={} cursor_abs={} cursor_local={} cursor_col={} rows={:?}",
            win.scroll_top(),
            win.local_visual_row(win.scroll_top()),
            win.cursor_abs_row(),
            win.cursor_row(),
            win.cursor_col(),
            app.ui.buf(win.buf).unwrap().lines(),
        );
    }

    #[test]
    fn transcript_tail_follow_tracks_growth_through_render_projection() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let before_top = app.transcript_win().scroll_top();

        app.push_block(smelt_core::Block::Text {
            content: "line 100".into(),
        });
        app.render_normal_to(&mut std::io::sink());

        let win = app.transcript_win();
        let vp = win.viewport.expect("render populated transcript viewport");
        let buf = app.ui.buf(win.buf).expect("transcript buffer");
        assert!(
            win.is_at_tail(buf, vp.rect.height),
            "tail-follow render should end at tail after transcript growth"
        );
        assert!(
            win.scroll_top() >= before_top,
            "tail-follow should not move upward when rows are appended"
        );
        let rendered_rows = buf.lines();
        assert!(rendered_rows.iter().any(|line| line == "line 100"));
        assert!(
            !rendered_rows.iter().any(|line| line == "line 0"),
            "tail projection should stay bounded after growth"
        );
    }

    #[test]
    fn transcript_wheel_down_to_bottom_reengages_tail_follow() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let tail_top = app.transcript_win().scroll_top();
        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            row: vp.rect.y,
            column: vp.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        app.render_normal_to(&mut std::io::sink());
        assert!(
            app.transcript_win().scroll_top() < tail_top,
            "wheel up should move off tail"
        );
        assert!(!app.transcript_win().is_following_tail());

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            row: vp.rect.y,
            column: vp.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        app.render_normal_to(&mut std::io::sink());

        let win = app.transcript_win();
        assert_eq!(win.scroll_top(), tail_top);
        assert!(win.is_following_tail());
    }

    #[test]
    fn transcript_wheel_down_at_tail_keeps_tail_follow_before_projection() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let tail_top = app.transcript_win().scroll_top();
        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        assert!(app.transcript_win().is_following_tail());

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            row: vp.rect.y,
            column: vp.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });

        let win = app.transcript_win();
        assert_eq!(win.scroll_top(), tail_top);
        assert!(
            win.is_following_tail(),
            "overscrolling downward at tail must not transiently pin before projection"
        );

        app.render_normal_to(&mut std::io::sink());
        let win = app.transcript_win();
        assert_eq!(win.scroll_top(), tail_top);
        assert!(win.is_following_tail());
    }

    #[test]
    fn transcript_page_down_to_bottom_reengages_tail_follow() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let tail_top = app.transcript_win().scroll_top();
        let viewport_rows = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport")
            .rect
            .height;
        let start_top = tail_top.saturating_sub(viewport_rows as crate::smelt_edit::RowIndex);
        app.transcript_win_mut().pin_scroll(start_top);
        assert!(!app.transcript_win().is_following_tail());

        app.record_transcript_scroll_intent(
            "page_down",
            TranscriptScrollIntent::PageDelta { pages: 1 },
            start_top,
        );
        app.render_normal_to(&mut std::io::sink());

        let win = app.transcript_win();
        assert_eq!(win.scroll_top(), tail_top);
        assert!(win.is_following_tail());
    }

    #[test]
    fn transcript_scrollbar_click_bottom_reengages_tail_follow() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let tail_top = app.transcript_win().scroll_top();
        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        let bar = vp.scrollbar.expect("transcript scrollbar");
        let start_top = tail_top.saturating_sub(vp.rect.height as crate::smelt_edit::RowIndex);
        app.transcript_win_mut().pin_scroll(start_top);
        assert!(!app.transcript_win().is_following_tail());

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: vp.rect.bottom().saturating_sub(1),
            column: bar.col,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        app.render_normal_to(&mut std::io::sink());

        let win = app.transcript_win();
        assert_eq!(win.scroll_top(), tail_top);
        assert!(win.is_following_tail());
    }

    #[test]
    fn transcript_scrollbar_gesture_preserves_prompt_focus_until_content_click() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.render_normal_to(&mut std::io::sink());
        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        let bar = vp.scrollbar.expect("transcript scrollbar");
        app.app_focus = AppFocus::Prompt;
        app.ui.set_focus(crate::app::PROMPT_WIN);

        app.handle_mouse(left_down(bar.col, vp.rect.y));
        assert_eq!(
            app.ui.capture(),
            Some(HitTarget::Scrollbar {
                owner: crate::app::TRANSCRIPT_WIN
            })
        );
        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert_eq!(app.ui.focus(), Some(crate::app::PROMPT_WIN));

        app.handle_mouse(left_drag(bar.col, vp.rect.bottom().saturating_sub(1)));
        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert_eq!(app.ui.focus(), Some(crate::app::PROMPT_WIN));

        app.handle_mouse(left_up(bar.col, vp.rect.bottom().saturating_sub(1)));
        assert_eq!(app.ui.capture(), None);
        assert_eq!(app.app_focus, AppFocus::Prompt);
        assert_eq!(app.ui.focus(), Some(crate::app::PROMPT_WIN));

        app.handle_mouse(left_down(vp.rect.x, vp.rect.y));
        assert_eq!(app.app_focus, AppFocus::Content);
        assert_eq!(app.ui.focus(), Some(crate::app::TRANSCRIPT_WIN));
    }

    #[test]
    fn transcript_pinned_scroll_does_not_tail_follow_after_growth() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let tail_top = app.transcript_win().scroll_top();
        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");

        for _ in 0..12 {
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                row: vp.rect.y,
                column: vp.rect.x,
                modifiers: crossterm::event::KeyModifiers::NONE,
            });
        }
        app.render_normal_to(&mut std::io::sink());
        let pinned_top = app.transcript_win().scroll_top();
        assert!(pinned_top < tail_top, "wheel up should move off tail");
        assert!(!app.transcript_win().is_following_tail());

        app.push_block(smelt_core::Block::Text {
            content: "line 100".into(),
        });
        app.render_normal_to(&mut std::io::sink());

        let win = app.transcript_win();
        let rendered_rows = app.ui.buf(win.buf).unwrap().lines();
        assert_eq!(win.scroll_top(), pinned_top);
        assert!(!win.is_following_tail());
        assert!(
            !rendered_rows.iter().any(|line| line == "line 100"),
            "pinned projection should not rematerialize the tail after growth"
        );
    }

    #[test]
    fn transcript_drag_after_tail_render_starts_from_clicked_row() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());

        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        let (start_rel, expected_start) = {
            let win = app.transcript_win();
            let top = win.scroll_top();
            let buf = app.ui.buf(win.buf).expect("transcript buffer");
            (0..vp.rect.height)
                .find_map(|rel| {
                    let local = win
                        .local_visual_row(top.saturating_add(rel as crate::smelt_edit::RowIndex))
                        as usize;
                    let line = buf.get_line(local)?;
                    line.starts_with("line ").then(|| (rel, line.to_string()))
                })
                .expect("visible transcript line")
        };
        let end_rel = start_rel
            .saturating_add(2)
            .min(vp.rect.height.saturating_sub(1));

        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: vp.rect.y.saturating_add(start_rel),
            column: vp.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            row: vp.rect.y.saturating_add(end_rel),
            ..down
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..drag
        };

        app.handle_mouse(down);
        app.render_normal_to(&mut std::io::sink());
        app.handle_mouse(drag);
        app.render_normal_to(&mut std::io::sink());
        app.handle_mouse(up);

        let yanked = app.core.clipboard.kill_ring.current().text();
        assert!(
            yanked.starts_with(&expected_start),
            "selection should start at clicked row {expected_start:?}, got {yanked:?}"
        );
        assert!(
            !yanked.contains("line 0"),
            "selection started from the top of the transcript: {yanked:?}"
        );
    }

    #[test]
    fn row_document_transcript_drag_renders_cursor_and_selection_while_captured() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());

        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        let start_rel = 3u16;
        let end_rel = 5u16;
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: vp.rect.y.saturating_add(start_rel),
            column: vp.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            row: vp.rect.y.saturating_add(end_rel),
            ..down
        };

        app.handle_mouse(down);
        app.render_normal_to(&mut std::io::sink());
        app.handle_mouse(drag);
        app.render_normal_to(&mut std::io::sink());

        let win = app.transcript_win();
        assert_eq!(win.cursor_screen_row(vp.rect.height), Some(end_rel));
        let visual = app.ui.theme().get("Visual").bg;
        assert!(
            app.ui
                .flushed_snapshot()
                .styles
                .iter()
                .flatten()
                .any(|style| style.bg == visual),
            "row-backed drag selection should paint while capture freezes transcript materialization"
        );
    }

    #[test]
    fn transcript_drag_while_streaming_keeps_clicked_anchor() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        for i in 0..100 {
            app.push_block(smelt_core::Block::Text {
                content: format!("line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());

        let vp = app
            .transcript_win()
            .viewport
            .expect("render populated transcript viewport");
        let (start_rel, expected_start) = {
            let win = app.transcript_win();
            let top = win.scroll_top();
            let buf = app.ui.buf(win.buf).expect("transcript buffer");
            (0..vp.rect.height)
                .find_map(|rel| {
                    let local = win
                        .local_visual_row(top.saturating_add(rel as crate::smelt_edit::RowIndex))
                        as usize;
                    let line = buf.get_line(local)?;
                    line.starts_with("line ").then(|| (rel, line.to_string()))
                })
                .expect("visible transcript line")
        };
        let end_rel = start_rel
            .saturating_add(2)
            .min(vp.rect.height.saturating_sub(1));

        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: vp.rect.y.saturating_add(start_rel),
            column: vp.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            row: vp.rect.y.saturating_add(end_rel),
            ..down
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..drag
        };

        app.handle_mouse(down);
        app.push_block(smelt_core::Block::Text {
            content: "streamed after selection started".into(),
        });
        app.render_normal_to(&mut std::io::sink());
        app.handle_mouse(drag);
        app.render_normal_to(&mut std::io::sink());
        app.handle_mouse(up);

        let yanked = app.core.clipboard.kill_ring.current().text();
        assert!(
            yanked.starts_with(&expected_start),
            "streaming during drag should keep selection anchored at clicked row {expected_start:?}, got {yanked:?}"
        );
        assert!(
            !yanked.contains("streamed after selection started"),
            "selection anchor jumped to streamed tail content: {yanked:?}"
        );
    }
    #[test]
    fn transcript_mouse_drag_copies_raw_math_after_virtual_projection() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        let source = r"\[\frac{a}{b}\]";
        app.push_block(smelt_core::Block::Text {
            content: format!("before\n\n{source}\n\nafter").into(),
        });
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        let win = app.transcript_win();
        let viewport = win.viewport.expect("transcript viewport");
        let top = win.scroll_top();
        let buf = app.ui.buf(win.buf).unwrap();
        let math_row = (0..buf.line_count())
            .find(|&row| buf.decoration_at(row).atomic_source_text.as_deref() == Some(source))
            .expect("projected equation retains its original Markdown");
        let before_row = (0..math_row)
            .rev()
            .find(|&row| {
                buf.get_line(row)
                    .is_some_and(|line| line.contains("before"))
            })
            .unwrap();
        let local_top = win.local_visual_row(top) as usize;
        let row_at = |local: usize| viewport.rect.y + (local - local_top) as u16;
        let column = viewport.rect.x + viewport.gutter_width + 2;
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: row_at(before_row),
            column,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            row: row_at(math_row),
            ..down
        };
        app.handle_content_mouse(down, 1);
        app.handle_content_mouse(drag, 1);
        let copied = app
            .handle_content_mouse(
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    ..drag
                },
                1,
            )
            .expect("mouse drag copies text");
        assert!(copied.clipboard.contains(source), "{:?}", copied.clipboard);
        assert!(!copied.clipboard.contains('\u{10eeee}'));
    }

    #[test]
    fn transcript_click_uses_local_row_in_tail_projection() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        let buf_id = app.transcript_win().buf;
        {
            let buf = app.ui.buf_mut(buf_id).expect("transcript buffer");
            buf.set_all_lines(vec!["alpha".into(), ">>>>target".into()]);
            buf.add_highlight_group_with_meta(
                1,
                0,
                4,
                smelt_core::theme::intern("Normal"),
                smelt_core::buffer::SpanMeta::unselectable(),
            );
        }

        let viewport = crate::smelt_edit::WindowViewport::new(
            crate::smelt_edit::Rect::new(3, 5, 40, 2),
            40,
            22,
            20,
            None,
        );
        {
            let win = app
                .ui
                .win_mut(crate::app::TRANSCRIPT_WIN)
                .expect("transcript window");
            win.set_materialized_rows(20, 2, 22);
            win.pin_scroll(20);
            win.scroll_left = 0;
            win.viewport = Some(viewport);
        }

        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: viewport.rect.y,
            column: viewport.rect.x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        };

        app.handle_content_mouse(down, 1);
        app.handle_content_mouse(up, 1);

        let win = app.transcript_win();
        assert_eq!(win.cursor_abs_row(), 20);
        assert_eq!(win.cursor_col(), 0);
    }

    #[test]
    fn prompt_triple_click_yanks_only_clicked_source_line() {
        let mut app = crate::app::test_harness::TestApp::builder().build().tui;
        let source = "first line\nsecond line\nthird line";
        {
            let buf = app
                .ui
                .buf_mut(crate::app::PROMPT_EDIT_BUF)
                .expect("prompt edit buffer");
            buf.set_source(source.into());
            buf.ensure_rendered_at(80);
        }
        let viewport = crate::smelt_edit::WindowViewport::new(
            crate::smelt_edit::Rect::new(0, 0, 80, 5),
            80,
            3,
            0,
            None,
        );
        app.ui
            .win_mut(crate::app::PROMPT_WIN)
            .expect("prompt window")
            .viewport = Some(viewport);

        for (row, expected) in [(0, "first line"), (1, "second line"), (2, "third line")] {
            app.handle_prompt_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    row,
                    column: 2,
                    modifiers: crossterm::event::KeyModifiers::NONE,
                },
                3,
            );
            app.handle_prompt_mouse(
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    row,
                    column: 2,
                    modifiers: crossterm::event::KeyModifiers::NONE,
                },
                3,
            );

            assert_eq!(app.core.clipboard.kill_ring.current().text(), expected);
        }
    }
}
