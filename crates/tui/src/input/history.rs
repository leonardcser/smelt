use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use smelt_buffer::attached::AttachedText;
use smelt_core::fuzzy::history::HistoryIndex;
use smelt_core::word_model::{Prediction, WordModel};

/// What a history step brings back into the prompt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Recall<'a> {
    /// A saved prompt.
    Entry(&'a str),
    /// The prompt as it was before browsing began, with its attachments.
    Draft(AttachedText),
}

/// Workers share the entire saved history. Submitting during a lookup copies
/// only handles to prompts from this session, never the prompt text.
#[derive(Clone)]
struct Entries {
    saved: Arc<Vec<String>>,
    submitted: Arc<Vec<Arc<str>>>,
}

impl Entries {
    fn len(&self) -> usize {
        self.saved.len() + self.submitted.len()
    }

    fn get(&self, index: usize) -> &str {
        if index < self.saved.len() {
            &self.saved[index]
        } else {
            &self.submitted[index - self.saved.len()]
        }
    }
}

/// Saves prompts in the order they were submitted. A submission never waits for
/// storage, but dropping this does.
struct Saver {
    prompts: Option<mpsc::Sender<Arc<str>>>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    fn spawn(store: smelt_store::Store) -> Self {
        let (prompts, submitted) = mpsc::channel::<Arc<str>>();
        let save = move || {
            for prompt in submitted {
                // Recall still has it for as long as this process runs.
                let _ = store.push_prompt(&prompt);
            }
        };
        let thread = std::thread::Builder::new().name("prompt-history".into());
        Self {
            prompts: Some(prompts),
            thread: thread.spawn(save).ok(),
        }
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.prompts.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Input-history recall over the prompts saved in the store.
pub struct History {
    store: smelt_store::Store,
    /// Started by the first prompt.
    saver: Option<Saver>,
    entries: Entries,
    cursor: usize,
    /// The prompt set aside by the first step up, returned by the last step down.
    draft: AttachedText,
    /// Search index over `entries`, built on first search after a change.
    search_index: OnceCell<HistoryIndex>,
    /// Only lookup workers acquire this lock, never the input thread.
    prefixes: Arc<Mutex<PrefixIndex>>,
    /// Only prediction workers acquire this lock, never the input thread.
    words: Arc<Mutex<WordIndex>>,
}

impl History {
    pub fn load(store: smelt_store::Store) -> Self {
        let saved = store.prompts().unwrap_or_default();
        Self {
            store,
            saver: None,
            cursor: saved.len(),
            entries: Entries {
                saved: Arc::new(saved),
                submitted: Arc::default(),
            },
            draft: AttachedText::default(),
            search_index: OnceCell::new(),
            prefixes: Arc::default(),
            words: Arc::default(),
        }
    }

    /// Recalls `entry` first from now on, and saves it unless it repeats the
    /// latest one.
    pub fn push(&mut self, entry: String) {
        self.draft = AttachedText::default();
        self.cursor = self.entries.len();
        if entry.is_empty() || self.entries().next_back() == Some(entry.as_str()) {
            return;
        }
        let entry: Arc<str> = entry.into();
        let saver = self
            .saver
            .get_or_insert_with(|| Saver::spawn(self.store.clone()));
        if let Some(prompts) = &saver.prompts {
            let _ = prompts.send(entry.clone());
        }
        Arc::make_mut(&mut self.entries.submitted).push(entry);
        self.cursor += 1;
        self.search_index.take();
    }

    /// Waits until every submitted prompt is saved.
    #[cfg(test)]
    pub(crate) fn wait_for_saves(&mut self) {
        self.saver = None;
    }

    /// Step to the next older entry. The first step sets `current` aside as
    /// the draft; `current` is only built when that happens.
    pub fn up(&mut self, current: impl FnOnce() -> AttachedText) -> Option<&str> {
        if self.entries.len() == 0 {
            return None;
        }
        if self.cursor == self.entries.len() {
            self.draft = current();
        }
        if self.cursor > 0 {
            self.cursor -= 1;
            Some(self.entries.get(self.cursor))
        } else {
            None
        }
    }

    /// Step to the next newer entry, or past the newest back to the draft.
    pub fn down(&mut self) -> Option<Recall<'_>> {
        if self.cursor >= self.entries.len() {
            return None;
        }
        self.cursor += 1;
        if self.cursor == self.entries.len() {
            Some(Recall::Draft(std::mem::take(&mut self.draft)))
        } else {
            Some(Recall::Entry(self.entries.get(self.cursor)))
        }
    }

    /// All entries, oldest first.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &str> + DoubleEndedIterator {
        (0..self.entries.len()).map(|index| self.entries.get(index))
    }

    pub(crate) fn search_index(&self) -> &HistoryIndex {
        self.search_index
            .get_or_init(|| HistoryIndex::build(self.entries()))
    }

    #[cfg(test)]
    pub(crate) fn before_next_lookup(&self, hook: impl FnOnce() + Send + 'static) {
        self.prefixes.lock().unwrap().before_lookup = Some(Box::new(hook));
    }

    /// Capture the visible history before dispatch. Workers may run out of order.
    pub(crate) fn continuations(
        &self,
        prefix: String,
        limit: usize,
        max_bytes: usize,
    ) -> impl FnOnce() -> Vec<String> + use<> {
        let entries = self.entries.clone();
        let prefixes = Arc::clone(&self.prefixes);
        move || {
            let _perf = smelt_perf::perf::begin("history:continuations");
            let mut key = normalized(&prefix);
            if key.is_empty() || limit == 0 || key.len() >= max_bytes {
                return Vec::new();
            }
            if prefix.ends_with(|c: char| c.is_ascii_whitespace()) {
                key.push(' ');
            }
            let mut index = prefixes.lock().unwrap();
            index.lookup(&entries, &key, limit, max_bytes)
        }
    }

    /// Train lazily, off the UI thread. Drop obsolete requests when a newer
    /// worker has already learned submissions outside this snapshot.
    pub(crate) fn complete(&self, text: String) -> impl FnOnce() -> Option<Prediction> + use<> {
        let entries = self.entries.clone();
        let words = Arc::clone(&self.words);
        move || {
            let _perf = smelt_perf::perf::begin("history:complete");
            if !predictable_prompt(&text) {
                return None;
            }
            let mut index = words.lock().unwrap();
            if index.indexed > entries.len() {
                return None;
            }
            for i in index.indexed..entries.len() {
                let prompt = entries.get(i);
                if predictable_prompt(prompt) {
                    index.model.observe(prompt);
                }
            }
            index.indexed = entries.len();
            index.model.complete_draft(&text)
        }
    }
}

// Don't learn from or complete commands, shell escapes or large pastes.
fn predictable_prompt(text: &str) -> bool {
    text.len() <= 4000 && !text.trim_start().starts_with(['/', '!', ':'])
}

#[derive(Default)]
struct WordIndex {
    indexed: usize,
    model: WordModel,
}

fn normalized(text: &str) -> String {
    let mut key = String::new();
    for word in text.split_ascii_whitespace() {
        if !key.is_empty() {
            key.push(' ');
        }
        key.push_str(word);
    }
    key.make_ascii_lowercase();
    key
}

#[derive(Default)]
struct PrefixIndex {
    indexed: usize,
    positions: BTreeMap<String, Vec<usize>>,
    #[cfg(test)]
    before_lookup: Option<Box<dyn FnOnce() + Send>>,
}

impl PrefixIndex {
    fn lookup(
        &mut self,
        entries: &Entries,
        key: &str,
        limit: usize,
        max_bytes: usize,
    ) -> Vec<String> {
        #[cfg(test)]
        if let Some(hook) = self.before_lookup.take() {
            hook();
        }
        let end = entries.len();
        for i in self.indexed..end {
            let text = entries.get(i);
            if !text.contains(['\r', '\n']) {
                self.positions.entry(normalized(text)).or_default().push(i);
            }
        }
        self.indexed = self.indexed.max(end);

        // Strict extensions form a contiguous range immediately after the key.
        let mut best = BinaryHeap::new();
        for (name, positions) in self.positions.range::<str, _>((Excluded(key), Unbounded)) {
            if !name.starts_with(key) {
                break;
            }
            // A newer worker may already have indexed later submissions.
            let frequency = positions.partition_point(|&i| i < end);
            if frequency == 0 {
                continue;
            }
            let latest = positions[frequency - 1];
            if entries.get(latest).len() <= max_bytes {
                best.push(Reverse((frequency, latest)));
                if best.len() > limit {
                    best.pop();
                }
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|Reverse((_, latest))| entries.get(latest).to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::load(smelt_store::Store::new(dir.path()));
        (dir, history)
    }

    fn collect(h: &History) -> Vec<&str> {
        h.entries().collect()
    }

    #[test]
    fn new_nonempty_prompts_are_saved_in_order() {
        let (dir, mut h) = history();
        for prompt in ["hello", "", "hello", "bye"] {
            h.push(prompt.into());
        }
        assert_eq!(collect(&h), ["hello", "bye"]);
        drop(h);
        let saved = smelt_store::Store::new(dir.path()).prompts().unwrap();
        assert_eq!(saved, ["hello", "bye"]);
    }

    #[test]
    fn a_new_prompt_is_the_first_to_be_recalled() {
        let (_dir, mut h) = history();
        h.push("a".into());
        h.push("hello".into());
        h.push("world".into());
        assert_eq!(collect(&h).last(), Some(&"world"));
    }

    #[test]
    fn push_dedupes_consecutive_duplicates() {
        let (_dir, mut h) = history();
        for entry in ["a", "a", "b", "a"] {
            h.push(entry.into());
        }
        assert_eq!(collect(&h), ["a", "b", "a"]);
    }

    #[test]
    fn up_walks_back_through_entries_and_returns_none_at_top() {
        let (_dir, mut h) = history();
        for entry in ["a", "b", "c"] {
            h.push(entry.into());
        }
        assert_eq!(h.up(|| AttachedText::plain("draft")), Some("c"));
        assert_eq!(h.up(|| unreachable!()), Some("b"));
        assert_eq!(h.up(|| unreachable!()), Some("a"));
        assert_eq!(h.up(|| unreachable!()), None);
    }

    #[test]
    fn up_returns_none_when_history_empty() {
        let (_dir, mut h) = history();
        assert_eq!(h.up(|| AttachedText::plain("anything")), None);
    }

    #[test]
    fn down_returns_the_draft_saved_by_the_first_up_with_its_attachments() {
        let (_dir, mut h) = history();
        h.push("a".into());
        h.push("b".into());
        let draft = AttachedText::new(
            format!("look {}", smelt_buffer::ATTACHMENT_MARKER),
            vec![smelt_buffer::attachment::Attachment::image(
                "shot.png".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        let _ = h.up(|| draft.clone());
        let _ = h.up(|| unreachable!());
        assert_eq!(h.down(), Some(Recall::Entry("b")));
        assert_eq!(h.down(), Some(Recall::Draft(draft)));
        assert_eq!(h.down(), None);
    }

    #[test]
    fn push_resets_cursor_back_to_end_after_navigation() {
        let (_dir, mut h) = history();
        h.push("a".into());
        h.push("b".into());
        let _ = h.up(AttachedText::default);
        h.push("c".into());
        assert_eq!(h.up(AttachedText::default), Some("c"));
    }

    #[test]
    fn continuation_requests_keep_their_own_history_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = smelt_store::Store::new(dir.path());
        store.push_prompt("check café").unwrap();
        let mut h = History::load(store);
        assert_eq!(h.continuations("check ".into(), 5, 11)(), ["check café"]);
        h.push("check tea".into());
        let pending = h.continuations("check ".into(), 5, 11);
        h.push("Check café".into());
        h.push("check milk".into());
        assert_eq!(
            h.continuations("check ".into(), 2, 11)(),
            ["Check café", "check milk"]
        );
        assert_eq!(pending(), ["check tea", "check café"]);
        assert_eq!(
            h.continuations("check ".into(), 5, 10)(),
            ["check milk", "check tea"]
        );
        assert!(h.continuations("check".into(), 0, 11)().is_empty());
        assert!(h.continuations(" ".into(), 5, 11)().is_empty());
    }

    #[test]
    fn completion_skips_commands_and_large_pastes_but_uses_the_current_draft() {
        let (_dir, mut h) = history();
        for prompt in [" /model graphite", "!echo graphite", ":set graphite"] {
            h.push(prompt.into());
        }
        h.push("graphite ".repeat(500));
        assert_eq!(h.complete("gra".into())(), None);
        assert_eq!(
            h.complete("use graphite then gra".into())().unwrap().suffix,
            "phite"
        );
        assert_eq!(h.complete("/ask graphite then gra".into())(), None);
        assert_eq!(
            h.complete(format!("{} gra", "graphite ".repeat(500)))(),
            None
        );
    }

    #[test]
    fn completion_workers_never_learn_from_future_prompts() {
        let (_dir, mut h) = history();
        h.push("deploy staging".into());
        let pending = h.complete("dep".into());
        assert_eq!(h.complete("dep".into())(), None);
        h.push("deploy prod".into());
        assert_eq!(h.complete("dep".into())().unwrap().suffix, "loy");
        assert_eq!(pending(), None);
    }

    #[test]
    fn search_sees_entries_pushed_after_a_previous_search() {
        let (_dir, mut h) = history();
        h.push("deploy staging".into());
        assert_eq!(h.search_index().search("deploy", 10), vec![0]);
        h.push("deploy prod".into());
        assert_eq!(h.search_index().search("deploy", 10), vec![1, 0]);
        h.push("deploy staging".into());
        let latest = h.search_index().matches("deploy", 1).next().unwrap();
        assert_eq!((latest.index, latest.frequency), (2, 2));
    }
}
