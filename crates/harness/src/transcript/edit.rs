//! Changes to the transcript of a session.

use protocol::HistoryItem;
use smelt_session::document::{DocumentChange, HistoryMutation};
use smelt_transcript::transcript_model::{Block, BlockOrigin};

use super::{Document, SessionTranscript};

/// Changes the records with `change`. The session needs a save if they now
/// differ from the stored ones.
pub(crate) fn edit<R>(
    document: &mut Document,
    change: impl FnOnce(&mut SessionTranscript) -> R,
) -> R {
    let records = document.records_mut();
    let before = records.history().record_change_generation();
    let result = change(records);
    if records.history().record_change_generation() != before {
        document.record_change();
    }
    result
}

/// Commits a request's history item with the transcript block that shows it.
pub(crate) fn commit_request_item(
    document: &mut Document,
    item: HistoryItem,
    block: Option<Block>,
) -> DocumentChange {
    if let Some(block) = block {
        let index = document.history_len();
        document
            .records_mut()
            .transcript
            .push_with_origin(block, BlockOrigin::History(index));
    }
    document.apply_history(HistoryMutation::AppendItem { item })
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::feed::{Entries, Entry, EntryChange, Find, Place, Wanted};
    use protocol::{Content, ReasoningEffort, StyledLines};
    use serde::Deserialize;
    use smelt_session::document::{MetadataMutation, RuntimeSessionMetadata};
    use smelt_session::{ContextTokenIdentity, RecordLog, Session, SessionDocument};
    use smelt_transcript::content::stream_parser::{StreamParser, ToolStart};
    use smelt_transcript::transcript_model::{transcript_search_text, ToolState, ToolStatus};
    use std::collections::{HashMap, VecDeque};
    use std::time::{Duration, Instant};

    fn document(session: Session) -> Document {
        SessionDocument::new(session, SessionTranscript::default(), None)
    }

    #[test]
    fn committed_request_block_points_at_its_history_item() {
        let mut session = Session::new(1, std::path::PathBuf::from("/tmp"));
        session
            .history
            .push(HistoryItem::user(Content::text("existing")));
        let mut document = document(session);

        let result = commit_request_item(
            &mut document,
            HistoryItem::user(Content::text("new")),
            Some(user_block("new")),
        );

        assert!(result.session_dirty);
        assert_eq!(result.history_idx, Some(1));
        assert_eq!(result.history_dirty_from, Some(1));
        assert_eq!(document.history_len(), 2);
        assert_eq!(
            document.session().first_user_message.as_deref(),
            Some("new")
        );
        let transcript = document.records().history();
        assert_eq!(transcript.block_origin_at(0), Some(BlockOrigin::History(1)));
        assert!(transcript.has_record_changes());
    }

    /// Whether `change` made the document differ from what is stored.
    fn counts<R>(
        document: &mut Document,
        parser: &mut StreamParser,
        change: impl FnOnce(&mut StreamParser, &mut SessionTranscript) -> R,
    ) -> bool {
        let before = document.revision();
        edit(document, |records| change(parser, records));
        document.revision() != before
    }

    #[test]
    fn an_edit_counts_when_it_changes_what_is_stored() {
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        let mut parser = StreamParser::new();
        let now = Instant::now();
        let text = |content: &str| Block::Text {
            content: content.into(),
        };
        let tool = |id: u64| ToolStart {
            invocation_id: protocol::InvocationId::new(id),
            call_id: format!("tool-{id}"),
            name: "bash".into(),
            summary: StyledLines::from_plain("bash"),
            args: HashMap::new(),
            preview_output: None,
            called_at_ms: 0,
        };
        let mut check = |what: &str, expected: bool, change: Edit| {
            let counted = counts(&mut document, &mut parser, change);
            assert_eq!(counted, expected, "{what}");
        };
        type Edit<'a> = &'a dyn Fn(&mut StreamParser, &mut SessionTranscript);

        check("a block", true, &|_, records| {
            records.transcript.push(text("saved"));
        });
        check("a blank block", false, &|_, records| {
            records.transcript.push(text(" \n\t "));
        });
        check("a preview", false, &|_, records| {
            records.show_compaction_preview("summary".into());
        });
        check("no preview any more", false, &|_, records| {
            records.clear_compaction_preview();
        });
        check("no drafts to clear", false, &|parser, records| {
            parser.clear_tool_drafts(records.history_mut());
        });
        check("streamed text", true, &|parser, records| {
            parser.append_streaming_text(records.history_mut(), "hello");
        });
        check("a call", true, &|parser, records| {
            parser.start_tool(records.history_mut(), tool(1), now);
        });
        check("the time of a call", false, &|parser, records| {
            let later = now + Duration::from_secs(2);
            parser.sync_active_tool_elapsed(records.history_mut(), later);
        });
        check("the end of a call", true, &|parser, records| {
            let id = protocol::InvocationId::new(1);
            parser.finish_tool(records.history_mut(), id, ToolStatus::Ok, None, None, now);
        });
        check("a draft", false, &|parser, records| {
            let (call, name) = (Some("tool-2".into()), Some("bash".into()));
            let history = records.history_mut();
            parser.append_tool_draft(history, "stream".into(), call, name, "{}".into());
        });
        check("the call that a draft becomes", true, &|parser, records| {
            parser.promote_tool_draft(records.history_mut(), Some("stream"), tool(2), now);
        });
        check("fewer records", true, &|_, records| {
            records.transcript.truncate_records(1);
        });
        check("the same records", false, &|_, records| {
            records.transcript.truncate_records(1);
        });
    }

    fn runtime_metadata() -> RuntimeSessionMetadata {
        RuntimeSessionMetadata {
            updated_at_ms: 20,
            mode: "agent".into(),
            reasoning_effort: ReasoningEffort::Low,
            model: Some("model-a".into()),
            fast_mode: false,
        }
    }

    /// A store the test writes to directly, standing in for the persist actor.
    struct TestStore {
        _root: tempfile::TempDir,
        store: smelt_store::Store,
    }

    impl TestStore {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let store = smelt_store::Store::new(root.path());
            Self { _root: root, store }
        }

        fn commit(
            &self,
            save: &smelt_session::writer::SessionSave,
        ) -> smelt_session::writer::DurableSave {
            let head = self
                .store
                .writer(&save.identity.id)
                .unwrap()
                .commit(&save.identity, &save.commit)
                .unwrap();
            smelt_session::writer::DurableSave {
                seq: save.seq,
                head,
            }
        }

        /// What one full write of `session` and `transcript` stores, under a fresh id.
        fn reference(
            &self,
            session: &Session,
            transcript: &SessionTranscript,
        ) -> (
            smelt_store::SessionState,
            Vec<HistoryItem>,
            Vec<smelt_store::StoredTranscriptBlock>,
        ) {
            let mut reference = session.clone();
            reference.id = "f".repeat(64);
            let mut commit = smelt_session::full_commit(&reference).unwrap();
            commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
                0,
                expected_records(transcript, &session.history),
            ));
            self.store
                .writer(&reference.id)
                .unwrap()
                .commit(&smelt_session::store_identity(&reference), &commit)
                .unwrap();
            let stored = self.stored(&reference.id);
            self.store.delete(&reference.id).unwrap();
            stored
        }

        fn stored(
            &self,
            id: &str,
        ) -> (
            smelt_store::SessionState,
            Vec<HistoryItem>,
            Vec<smelt_store::StoredTranscriptBlock>,
        ) {
            let reader = self.store.reader(id).unwrap();
            let state = reader.state().unwrap();
            let history = reader
                .history_range(0, state.head.history_len.get())
                .unwrap();
            let transcript = reader
                .transcript_range(0, state.head.transcript_record_count.get())
                .unwrap();
            (state, history, transcript)
        }
    }

    fn expected_records(
        transcript: &SessionTranscript,
        history: &[HistoryItem],
    ) -> Vec<smelt_store::StoredTranscriptBlock> {
        transcript
            .history()
            .block_records_with_ids()
            .iter()
            .map(|record| {
                let mut record = record.clone();
                // The store keeps only origins that name a history item of the block's kind.
                if let Some(BlockOrigin::History(origin)) = record.record.origin {
                    if !history.get(origin).is_some_and(|item| {
                        protocol::transcript_block_kind_matches_history_item(
                            record.record.block.kind(),
                            item,
                        )
                    }) {
                        record.record.origin = None;
                    }
                }
                record.to_stored().unwrap()
            })
            .collect()
    }

    /// The stored session matches one full write of the document, ignoring only
    /// the session id.
    fn assert_store_matches_document(store: &TestStore, document: &Document, context: &str) {
        let mut session = document.session().clone();
        session.history = document.history_range(0..document.history_len()).unwrap();
        let (mut state, history, transcript) = store.stored(&session.id);
        let (mut expected, expected_history, expected_transcript) =
            store.reference(&session, document.records());
        state.identity.id.clear();
        expected.identity.id.clear();
        assert_eq!(history, expected_history, "{context}: history");
        assert_eq!(transcript, expected_transcript, "{context}: transcript");
        assert_eq!(state, expected, "{context}: session state");
    }

    fn user_block(text: &str) -> Block {
        Block::User {
            text: text.into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        }
    }

    fn apply_generated_mutation(document: &mut Document, state: u64, label: &str) {
        let history_len = document.history_len();
        match state % 7 {
            0 | 1 => {
                commit_request_item(
                    document,
                    HistoryItem::user(Content::text(label)),
                    Some(user_block(label)),
                );
            }
            2 => {
                document.apply_history(HistoryMutation::AppendItem {
                    item: HistoryItem::assistant(protocol::AssistantStep::terminal(
                        Some(Content::text(label)),
                        None,
                        Vec::new(),
                    )),
                });
            }
            3 => {
                let content = label.into();
                edit(document, |records| {
                    records.transcript.push(Block::Text { content })
                });
            }
            4 => {
                document.apply_history(HistoryMutation::TruncateFrom {
                    index: (state as usize >> 8) % (history_len + 1),
                    user_turn_count: None,
                    identity: ContextTokenIdentity {
                        model: None,
                        api_base: None,
                        provider_type: None,
                    },
                });
            }
            5 => {
                document.apply_metadata(MetadataMutation::SetTitle {
                    title: label.into(),
                    slug: label.into(),
                    snapshot_history_len: history_len,
                });
            }
            _ => {
                document.apply_metadata(MetadataMutation::SetCwd {
                    cwd: format!("/tmp/{label}"),
                });
            }
        }
    }

    #[test]
    fn pipelined_saves_with_failures_converge_on_the_document() {
        for seed in 0..48_u64 {
            let store = TestStore::new();
            let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
            let mut queued: VecDeque<smelt_session::writer::SessionSave> = VecDeque::new();
            let mut writer_failed = false;
            let mut state = seed.wrapping_add(1);
            for step in 0..40 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let label = format!("{seed}:{step}");
                match (state >> 33) % 6 {
                    0..=2 => apply_generated_mutation(&mut document, state >> 3, &label),
                    3 => {
                        if let Some(save) = document.capture_save(runtime_metadata()).unwrap() {
                            queued.push_back(save);
                        }
                    }
                    4 => {
                        // The actor commits the oldest save, skipping ones that build
                        // on a failure until a resync arrives.
                        if let Some(save) = queued.pop_front() {
                            if writer_failed && !save.resync {
                                continue;
                            }
                            writer_failed = false;
                            let durable = store.commit(&save);
                            assert!(document.acknowledge(durable));
                        }
                    }
                    _ => {
                        if let Some(save) = queued.pop_front() {
                            if !writer_failed || save.resync {
                                writer_failed = true;
                                document.fail_save(save.seq);
                            }
                        }
                    }
                }
            }
            loop {
                if let Some(save) = document.capture_save(runtime_metadata()).unwrap() {
                    queued.push_back(save);
                }
                let Some(save) = queued.pop_front() else {
                    break;
                };
                if writer_failed && !save.resync {
                    continue;
                }
                writer_failed = false;
                let durable = store.commit(&save);
                document.acknowledge(durable);
            }
            assert!(!document.has_unsaved_work(), "seed {seed}");
            if store.store.exists(&document.session().id).unwrap() {
                assert_store_matches_document(&store, &document, &format!("seed {seed}"));
            }
        }
    }

    /// Every entry before the first one of `latest`, read page by page.
    fn page_back(document: &Document, latest: Vec<Entry>, bytes: usize) -> Option<Vec<Entry>> {
        let mut entries = latest;
        loop {
            let before = entries.first()?.id;
            let page = document.records().page(Wanted::Before(before), bytes)()?.found?;
            if page.entries.is_empty() {
                return Some(entries);
            }
            entries.splice(..0, page.entries);
        }
    }

    /// Every entry from `at` on, read page by page.
    fn page_on(document: &Document, at: Place, bytes: usize) -> Option<Entries> {
        let mut read = document.records().page(Wanted::At(at), bytes)()?.found?;
        while !read.end {
            let after = read.entries.last()?.id;
            let page = document.records().page(Wanted::After(after), bytes)()?.found?;
            assert!(page.end || !page.entries.is_empty());
            read.entries.extend(page.entries);
            read.end = page.end;
        }
        Some(read)
    }

    /// The entry that `find` is about, among all the `entries` of a transcript.
    fn next_that_shows(entries: &[Entry], find: &Find) -> Option<u64> {
        let at = |id| entries.iter().position(|entry| entry.id == id);
        let (from, until, all) = (at(find.from)?, at(find.until)?, entries.len());
        let mut order = (1..=all).map(|step| match find.backward {
            true => (from + all - step) % all,
            false => (from + step) % all,
        });
        let last = order.clone().position(|at| at == until)?;
        let shows = |at: &usize| {
            let entry = &entries[*at];
            let block = Block::deserialize(&entry.block).unwrap();
            let tool = entry.tool.as_ref();
            let tool = tool.map(|tool| ToolState::deserialize(tool).unwrap());
            let text = transcript_search_text(&block, tool.as_ref()).unwrap();
            text.contains(&find.text)
        };
        let first = Some(from).filter(|at| find.included && shows(at));
        let found = first.or_else(|| order.by_ref().take(last + 1).find(shows));
        found.map(|at| entries[at].id)
    }

    #[test]
    fn paging_and_searches_reach_every_entry_however_many_left_memory() {
        let store = TestStore::new();
        let mut whole = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        let mut document = document(whole.session().clone());
        let address = smelt_session::SessionStoreAddress::new(
            store.store.clone(),
            whole.session().id.clone(),
        );
        document.records_mut().set_store(Some(address));
        let latest = |document: &Document, bytes| {
            let changes = document.records().latest_entries(bytes).changes;
            let entry = |change| match change {
                EntryChange::Insert { entry, .. } => entry,
                other => panic!("{other:?}"),
            };
            changes.into_iter().map(entry).collect::<Vec<_>>()
        };
        let mut state = 7_u64;
        let (mut paged, mut from_store, mut above_known) = (0, 0, 0);
        let (mut moved, mut found, mut missed) = (0, 0, 0);
        for step in 0..600 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let choice = state >> 33;
            let label = format!("{step:03} {}", "text ".repeat(choice as usize % 9));
            for document in [&mut whole, &mut document] {
                let count = document.records().history().record_count();
                match choice % 8 {
                    // Shown, but never saved.
                    0 if choice.is_multiple_of(64) => {
                        let block = user_block(&label);
                        edit(document, |records| {
                            records
                                .transcript
                                .push_with_origin(block, BlockOrigin::Accepted)
                        });
                    }
                    _ if count > 60 && choice % 64 == 1 => {
                        apply_generated_mutation(document, choice / 7 * 7 + 4, &label);
                    }
                    _ => apply_generated_mutation(document, choice % 4, &label),
                }
            }
            if choice.is_multiple_of(5) {
                if let Some(save) = document.capture_save(runtime_metadata()).unwrap() {
                    document.acknowledge(store.commit(&save));
                }
                let history = document.records_mut().history_mut();
                history.keep_latest(choice as usize % 4_000);
            }
            let bytes = 200 + choice as usize % 2_000;
            let expected = latest(&whole, usize::MAX);
            let last = latest(&document, bytes).first().map(|entry| entry.id);
            let before = last.and_then(|id| document.records().page(Wanted::Before(id), 0)());
            if let Some(page) = before.and_then(|page| page.found) {
                let known = expected.iter().take_while(|entry| Some(entry.id) != last);
                let above = known.filter(|entry| entry.kind == "user").last();
                let id = page.prompt.map(|prompt| prompt.id);
                assert_eq!(id, above.map(|entry| entry.id), "step {step}");
                above_known += usize::from(id.is_some());
            }
            if let Some(entries) = page_back(&document, latest(&document, bytes), bytes) {
                assert_eq!(entries, expected, "step {step}");
                paged += 1;
                from_store += usize::from(latest(&document, usize::MAX).len() < expected.len());
            }
            let some = choice as usize / 64 % expected.len().max(1);
            let records = expected.iter().filter(|entry| entry.saved).count() as u64;
            let record = choice / 64 % (records + 1);
            let named = expected.get(some).map(|entry| Place::Entry(entry.id));
            let places = [Place::Start, Place::End, Place::Record(record)];
            for at in places.into_iter().chain(named) {
                let Some(page) = page_on(&document, at, bytes) else {
                    continue;
                };
                let context = format!("step {step}, {at:?}");
                let start = expected.len() - page.entries.len();
                assert_eq!(page.entries, expected[start..], "{context}");
                let (before, after) = expected.split_at(start);
                let saved = before.iter().filter(|entry| entry.saved).count() as u64;
                assert_eq!(page.first, saved, "{context}");
                let above = before.iter().rfind(|entry| entry.kind == "user");
                let prompt = page.prompt.map(|prompt| prompt.id);
                assert_eq!(prompt, above.map(|entry| entry.id), "{context}");
                match at {
                    Place::Start => assert_eq!(start, 0, "{context}"),
                    Place::End => {}
                    Place::Entry(id) => {
                        assert!(after.iter().any(|entry| entry.id == id), "{context}");
                    }
                    Place::Record(record) => assert!(saved <= record, "{context}"),
                }
                moved += 1;
            }
            let some = |part: usize| Some(expected.get(part % expected.len().max(1))?.id);
            let [from, until] = [some(choice as usize / 64), some(choice as usize / 512)];
            if let Some((from, until)) = from.zip(until) {
                let find = Find {
                    text: format!("{:03}", (step + 1) * choice as usize / 3 % (step + 9)),
                    from,
                    included: choice.is_multiple_of(7),
                    until,
                    backward: choice.is_multiple_of(3),
                };
                let context = format!("step {step}, {find:?}");
                let shows = next_that_shows(&expected, &find);
                if let Some(result) = document.records().find(find)(&|| false) {
                    assert_eq!(result.entry, shows, "{context}");
                    found += usize::from(shows.is_some());
                    missed += usize::from(shows.is_none());
                }
            }
        }
        assert!(found > 100 && missed > 100, "{found} {missed}");
        assert!(paged > 300 && from_store > 150, "{paged} {from_store}");
        assert!(above_known > 150, "{above_known}");
        assert!(moved > 1_200, "{moved}");
    }

    #[test]
    fn unchanged_document_captures_nothing() {
        let store = TestStore::new();
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        assert!(document.capture_save(runtime_metadata()).unwrap().is_none());
        apply_generated_mutation(&mut document, 0, "first");
        let save = document
            .capture_save(runtime_metadata())
            .unwrap()
            .expect("first change is captured");
        assert!(document.has_unsaved_work());
        assert!(!document.has_uncaptured_work());
        document.acknowledge(store.commit(&save));
        assert!(!document.has_unsaved_work());
        assert!(document.capture_save(runtime_metadata()).unwrap().is_none());
    }

    #[test]
    fn a_save_writes_only_the_changed_suffix() {
        let store = TestStore::new();
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        for index in 0..32 {
            apply_generated_mutation(&mut document, 0, &format!("user {index}"));
        }
        let save = document.capture_save(runtime_metadata()).unwrap().unwrap();
        document.acknowledge(store.commit(&save));

        apply_generated_mutation(&mut document, 0, "next");
        let save = document.capture_save(runtime_metadata()).unwrap().unwrap();
        let history = save.commit.history.as_ref().expect("history suffix");
        assert_eq!(history.start, 32);
        assert_eq!(history.items.len(), 1);
        let transcript = save.commit.transcript.as_ref().expect("transcript suffix");
        let written = transcript
            .ops
            .iter()
            .filter_map(|op| match op {
                smelt_store::TranscriptRecordOp::Put { idx, .. } => Some(*idx),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(written, [32]);
        assert!(
            save.commit.first_user_message.is_none(),
            "unchanged first message is not rewritten"
        );
        assert!(
            save.commit.checkpoint.is_none(),
            "unchanged checkpoint is not rewritten"
        );
        document.acknowledge(store.commit(&save));
        assert_store_matches_document(&store, &document, "suffix save");
    }

    #[test]
    fn a_failed_save_resyncs_everything_after_the_durable_head() {
        let store = TestStore::new();
        let mut document = document(Session::new(1, std::path::PathBuf::from("/tmp")));
        apply_generated_mutation(&mut document, 0, "durable");
        let save = document.capture_save(runtime_metadata()).unwrap().unwrap();
        document.acknowledge(store.commit(&save));

        apply_generated_mutation(&mut document, 0, "lost");
        let lost = document.capture_save(runtime_metadata()).unwrap().unwrap();
        apply_generated_mutation(&mut document, 0, "queued after loss");
        let skipped = document.capture_save(runtime_metadata()).unwrap().unwrap();
        assert!(!skipped.resync);
        assert!(document.fail_save(lost.seq));
        assert!(!document.fail_save(skipped.seq), "one failure resyncs once");
        assert!(document.has_uncaptured_work());

        let resync = document.capture_save(runtime_metadata()).unwrap().unwrap();
        assert!(resync.resync);
        assert_eq!(resync.commit.history.as_ref().unwrap().start, 1);
        document.acknowledge(store.commit(&resync));
        assert!(!document.has_unsaved_work());
        assert_store_matches_document(&store, &document, "after resync");
    }
}
