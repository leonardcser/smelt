//! How a turn keeps its conversation, and tells the host each change.

use super::Runner;
use protocol::{
    AssistantStep, CanonicalHistoryDelta, Content, HistoryAppend, HistoryAppendPlan,
    HistoryAppendPolicy, HistoryAppendResult, HistoryItem, HistoryNote, HistoryNoteKind,
    ModelHistoryCoordinates, ModelHistoryIndex, StartTurnInput, SteerId, TurnEvent,
};

impl Runner<'_> {
    pub(super) fn public_history_len(&self) -> usize {
        self.history
            .len()
            .saturating_sub(self.system_history_offset())
    }

    pub(super) fn system_history_offset(&self) -> usize {
        self.history
            .first()
            .is_some_and(|item| matches!(item, HistoryItem::System { .. })) as usize
    }

    fn raw_history_index(&self, public_idx: usize) -> usize {
        public_idx.saturating_add(self.system_history_offset())
    }

    fn mark_history_changed_from(&mut self, public_idx: usize) {
        self.next_history_changed_from = self.next_history_changed_from.min(public_idx);
        self.history_revision = self.history_revision.wrapping_add(1);
    }

    fn mark_append_history_changed(&mut self) {
        self.mark_history_changed_from(self.public_history_len());
    }

    pub(super) fn install_history(&mut self, input: StartTurnInput, history: Vec<HistoryItem>) {
        self.provider.reset_turn_state();
        let _perf = smelt_perf::perf::begin("kernel:turn:install_history");
        self.history = Vec::with_capacity(history.len() + 2);
        self.history
            .push(HistoryItem::system(&self.settings.system_prompt));
        self.history.extend(history);
        self.next_history_changed_from = self.public_history_len();
        self.push_current_turn_input(input);
    }

    fn push_current_turn_input(&mut self, input: StartTurnInput) {
        match input {
            StartTurnInput::User {
                content,
                display,
                command,
                sent_at_ms,
                image_placement,
            } if !content.is_empty() => {
                self.push_turn_content(content, display, command, sent_at_ms, image_placement);
            }
            StartTurnInput::Note { note } => {
                self.mark_append_history_changed();
                self.history.push(HistoryItem::note(note));
            }
            StartTurnInput::User { .. } => {}
        }
    }

    /// Append current-turn content that may be a synthetic internal note.
    fn push_turn_content(
        &mut self,
        content: Content,
        display: Option<String>,
        command: bool,
        sent_at_ms: Option<u64>,
        image_placement: Option<protocol::history::ImagePlacement>,
    ) {
        let sent_at_ms = sent_at_ms.unwrap_or_else(|| protocol::clock::unix_time_ms(self.clock));
        let mut item =
            protocol::history_item_from_user_content(content).with_sent_at_ms(sent_at_ms);
        if let HistoryItem::User {
            display: slot,
            command: is_command,
            image_placement: placement,
            ..
        } = &mut item
        {
            *slot = display;
            *is_command = command;
            *placement = image_placement;
        }
        self.mark_append_history_changed();
        self.history.push(item);
    }

    /// Joins steer `id` to the conversation, unless it was withdrawn or
    /// already joined.
    pub(super) fn commit_steer(&mut self, id: SteerId, input: StartTurnInput) {
        if !self.steers.commit(id) {
            return;
        }
        let sent_at_ms = input
            .sent_at_ms()
            .unwrap_or_else(|| protocol::clock::unix_time_ms(self.clock));
        let input = input.with_sent_at_ms(sent_at_ms);
        let first_index = self.public_history_len();
        self.push_current_turn_input(input);
        let delta = self.history_append_delta_from(first_index);
        self.emit(TurnEvent::Steered {
            turn_id: self.turn_id,
            ids: vec![id],
            delta,
        });
    }

    /// Append an assistant step atomically. When `invocations` is non-empty,
    /// every entry already carries its `ToolOutcome`, the only way to satisfy
    /// `AssistantStep`'s shape, so history never carries an orphan tool_use.
    pub(super) fn push_assistant_step(&mut self, step: AssistantStep) {
        self.mark_append_history_changed();
        self.history.push(HistoryItem::Assistant(step));
    }

    /// Commit a streamed-but-cancelled assistant message. The model never
    /// asked for any tools, so this is a terminal step.
    pub(super) fn commit_partial_assistant(
        &mut self,
        text: String,
        reasoning: String,
    ) -> Option<usize> {
        let content = (!text.trim().is_empty()).then(|| Content::text(text));
        let reasoning = (!reasoning.trim().is_empty()).then_some(reasoning);
        if content.is_none() && reasoning.is_none() {
            return None;
        }
        let first_index = self.public_history_len();
        self.push_assistant_step(AssistantStep::terminal(content, reasoning, Vec::new()));
        Some(first_index)
    }

    pub(super) fn install_system_prompt(&mut self, system_prompt: String) {
        self.settings.system_prompt = system_prompt;
        let replacement = HistoryItem::system(&self.settings.system_prompt);
        let changed = self.history.first_mut().is_some_and(|first| {
            if matches!(first, HistoryItem::System { .. }) && first != &replacement {
                *first = replacement;
                true
            } else {
                false
            }
        });
        if changed {
            self.history_revision = self.history_revision.wrapping_add(1);
        }
    }

    fn history_append_delta_from(&mut self, first_index: usize) -> CanonicalHistoryDelta {
        let start = self.raw_history_index(first_index).min(self.history.len());
        self.next_history_changed_from = self.public_history_len();
        CanonicalHistoryDelta {
            first_index: self
                .coordinates
                .canonical_index(ModelHistoryIndex::new(first_index)),
            items: self.history[start..].to_vec(),
        }
    }

    pub(super) fn emit_history_appended_from(&mut self, first_index: usize) {
        let delta = self.history_append_delta_from(first_index);
        if !delta.items.is_empty() {
            self.emit(TurnEvent::HistoryAppended {
                turn_id: self.turn_id,
                delta,
            });
        }
    }

    pub(super) fn replace_model_history(
        &mut self,
        history: Vec<HistoryItem>,
        coordinates: ModelHistoryCoordinates,
    ) {
        self.mark_history_changed_from(0);
        self.coordinates = coordinates;
        self.history.truncate(1);
        self.history.extend(history);
        self.emit_messages_snapshot();
    }

    /// Emit the canonical suffix affected by model-visible history changes.
    pub(super) fn emit_messages_snapshot(&mut self) {
        let _perf = smelt_perf::perf::begin("kernel:history:emit_snapshot");
        let update = self.unreported_history();
        self.emit(TurnEvent::HistoryUpdated {
            turn_id: self.turn_id,
            update,
        });
    }

    /// The canonical suffix the host has not heard of yet. System items are
    /// omitted.
    pub(super) fn unreported_history(&mut self) -> CanonicalHistoryDelta {
        let public = || {
            self.history
                .iter()
                .filter(|item| !matches!(item, HistoryItem::System { .. }))
        };
        let public_len = public().count();
        let first_changed_index = self
            .next_history_changed_from
            .max(self.coordinates.model_prefix_len())
            .min(public_len);
        let items = public().skip(first_changed_index).cloned().collect();
        self.next_history_changed_from = public_len;
        CanonicalHistoryDelta {
            first_index: self
                .coordinates
                .canonical_index(ModelHistoryIndex::new(first_changed_index)),
            items,
        }
    }

    pub(super) fn queue_history_item(&mut self, append: HistoryAppend) {
        if queue_context_history_item(&self.history, &mut self.pending_history_items, &append) {
            return;
        }

        let coalescing_note_kind = append.coalescing_note_kind();
        if coalescing_note_kind == Some(HistoryNoteKind::ModeChange) {
            if let Some(idx) = self
                .pending_history_items
                .iter()
                .position(|item| item.note_kind() == Some(HistoryNoteKind::ModeChange))
            {
                if mode_append_returns_to_base(&append) {
                    self.pending_history_items.remove(idx);
                } else {
                    self.pending_history_items[idx] = append.item;
                }
                return;
            }
            if self.history.last().and_then(HistoryItem::note_kind)
                == Some(HistoryNoteKind::ModeChange)
            {
                let changed_from = self.public_history_len().saturating_sub(1);
                let result = protocol::apply_history_append(&mut self.history, &append);
                if result != HistoryAppendResult::Unchanged {
                    self.mark_history_changed_from(changed_from);
                    self.emit_messages_snapshot();
                }
                return;
            }
        } else if let Some(kind) = coalescing_note_kind {
            if protocol::replace_last_note_kind(&mut self.pending_history_items, &append.item, kind)
            {
                return;
            }
            if protocol::replace_last_note_kind(&mut self.history, &append.item, kind) {
                self.mark_history_changed_from(0);
                self.emit_messages_snapshot();
                return;
            }
        }

        protocol::apply_history_append(&mut self.pending_history_items, &append);
    }

    pub(super) fn apply_pending_history_items(&mut self) {
        if self.pending_history_items.is_empty() {
            return;
        }
        let items = std::mem::take(&mut self.pending_history_items);
        let first_index = self.public_history_len();
        self.mark_append_history_changed();
        self.history.extend(items);
        self.emit_history_appended_from(first_index);
    }
}

fn mode_append_returns_to_base(append: &HistoryAppend) -> bool {
    let HistoryAppendPolicy::ModeChange { base } = &append.policy else {
        return false;
    };
    append
        .item
        .as_note()
        .and_then(HistoryNote::mode)
        .is_some_and(|mode| mode == base.as_str())
}

fn queue_context_history_item(
    history: &[HistoryItem],
    pending: &mut Vec<HistoryItem>,
    append: &HistoryAppend,
) -> bool {
    let (name, valid) = match &append.policy {
        HistoryAppendPolicy::SetContext { name } => (
            name,
            append.item.as_note().and_then(HistoryNote::context_name) == Some(name.as_str()),
        ),
        HistoryAppendPolicy::ClearContext { name } => (
            name,
            append.item.as_note().is_some_and(|note| {
                note.context_name() == Some(name.as_str()) && note.text().trim().is_empty()
            }),
        ),
        _ => return false,
    };
    if !valid {
        return true;
    }

    pending
        .retain(|item| item.as_note().and_then(HistoryNote::context_name) != Some(name.as_str()));
    let plan = protocol::plan_history_append(history, append)
        .expect("in-memory context append planning is infallible");
    debug_assert!(matches!(
        plan,
        HistoryAppendPlan::Unchanged | HistoryAppendPlan::Push
    ));
    if plan == HistoryAppendPlan::Push {
        pending.push(append.item.clone());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_runner;

    #[test]
    fn current_turn_input_classifies_notes_and_preserves_commands() {
        with_runner(|turn| {
            turn.push_turn_content(
                Content::text(protocol::delivery_note(
                    protocol::DeliveryChannel::Process,
                    "Background process 751225 exited with code 1.",
                    "",
                )),
                None,
                false,
                None,
                None,
            );
            turn.push_turn_content(
                Content::text(protocol::mode_change_note("now in write mode.")),
                None,
                false,
                None,
                None,
            );

            assert!(matches!(
                &turn.history[1],
                HistoryItem::Note(HistoryNote::Delivery { text, .. })
                    if text == "Background process 751225 exited with code 1."
            ));
            assert!(matches!(
                &turn.history[2],
                HistoryItem::Note(HistoryNote::ModeChange { text, .. })
                    if text == "now in write mode."
            ));
            let typed_note = HistoryNote::delivery(
                protocol::DeliveryEvent::process_ended(
                    "751225",
                    Some(1),
                    protocol::JobTermination::Exited,
                ),
                "",
            );
            turn.push_current_turn_input(StartTurnInput::note(typed_note.clone()));

            assert!(matches!(
                &turn.history[3],
                HistoryItem::Note(note) if note == &typed_note
            ));

            turn.push_current_turn_input(
                StartTurnInput::user_command(Content::text("expanded command body"), "/reflect")
                    .with_sent_at_ms(1_742_567_823_000),
            );
            assert!(matches!(
                &turn.history[4],
                HistoryItem::User {
                    content,
                    display: Some(display),
                    command: true,
                    sent_at_ms: Some(1_742_567_823_000),
                    ..
                } if content.text_content() == "expanded command body" && display == "/reflect"
            ));
        });
    }

    #[test]
    fn queued_context_updates_coalesce_without_rewriting_committed_history() {
        let history = vec![HistoryItem::note(HistoryNote::named_context(
            "goal",
            "committed",
        ))];
        let mut pending = Vec::new();
        let first = HistoryAppend::set_context(
            HistoryItem::note(HistoryNote::named_context("goal", "first")),
            "goal",
        );
        let second = HistoryAppend::set_context(
            HistoryItem::note(HistoryNote::named_context("goal", "second")),
            "goal",
        );
        let clear = HistoryAppend::clear_context("goal");
        let restore = HistoryAppend::set_context(history[0].clone(), "goal");

        assert!(queue_context_history_item(&history, &mut pending, &first));
        assert!(queue_context_history_item(&history, &mut pending, &second));
        assert_eq!(pending, vec![second.item]);
        assert!(queue_context_history_item(&history, &mut pending, &restore));
        assert!(pending.is_empty());

        assert!(queue_context_history_item(&history, &mut pending, &clear));
        assert_eq!(pending, vec![clear.item.clone()]);
        assert!(queue_context_history_item(&history, &mut pending, &clear));
        assert_eq!(pending, vec![clear.item.clone()]);
        assert!(queue_context_history_item(&history, &mut pending, &restore));
        assert!(pending.is_empty());

        let mut never_committed = Vec::new();
        assert!(queue_context_history_item(
            &[],
            &mut never_committed,
            &first
        ));
        assert!(queue_context_history_item(
            &[],
            &mut never_committed,
            &HistoryAppend::clear_context("goal")
        ));
        assert!(never_committed.is_empty());
    }
}
