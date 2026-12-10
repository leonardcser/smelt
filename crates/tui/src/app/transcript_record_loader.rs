//! Loads transcript record windows off the UI thread. A load reads whole
//! records, so a landed window is complete and never needs a second read.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(test)]
use std::thread;
use std::time::Instant;

use smelt_transcript::transcript_model::TranscriptBlockRecordWithId;

use super::latest_worker::{LatestWorker, Mailbox};
use super::transcript::TranscriptStoreAddress;

pub(crate) struct LoadedRecordWindow {
    pub(crate) start: smelt_store::TranscriptRecordOffset,
    pub(crate) total_count: usize,
    pub(crate) records: Vec<TranscriptBlockRecordWithId>,
    /// The record before `start`, which decides the gap above the window.
    pub(crate) above: Option<TranscriptBlockRecordWithId>,
}

impl std::fmt::Debug for LoadedRecordWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedRecordWindow")
            .field("start", &self.start)
            .field("total_count", &self.total_count)
            .field("record_count", &self.records.len())
            .finish()
    }
}

impl LoadedRecordWindow {
    pub(crate) fn end(&self) -> smelt_store::TranscriptRecordOffset {
        smelt_store::TranscriptRecordOffset::new(
            self.start.get().saturating_add(self.records.len()),
        )
    }

    #[cfg(test)]
    pub(crate) fn range(&self) -> Range<smelt_store::TranscriptRecordOffset> {
        self.start..self.end()
    }

    /// Decodes `slice`. `None` when it is empty or a record does not decode.
    pub(crate) fn from_slice(slice: smelt_store::TranscriptRecordSlice) -> Option<Self> {
        if slice.is_empty() {
            return None;
        }
        let _perf = smelt_perf::perf::begin("transcript:record_window:decode");
        smelt_perf::perf::record_value("transcript:record_window:decode_rows", slice.len() as u64);
        let start = slice.start;
        let total_count = slice.total_count;
        let (records, above) = slice.into_parts();
        let records = records
            .into_iter()
            .map(TranscriptBlockRecordWithId::try_from)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let above = above
            .map(TranscriptBlockRecordWithId::try_from)
            .transpose()
            .ok()?;
        Some(Self {
            start,
            total_count,
            records,
            above,
        })
    }
}

/// A window load the document waits for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingWindowLoad {
    pub(super) range: Range<smelt_store::TranscriptRecordOffset>,
    /// A load a semantic target needs, such as a search hit or a block jump.
    /// Viewport loads do not replace it until it lands.
    pub(super) semantic: bool,
    /// The stored record layout the range was computed in.
    pub(super) layout: u64,
}

#[derive(Default)]
pub(super) struct TranscriptWindowQueue {
    pending: Option<PendingWindowLoad>,
    revision: u64,
    dispatched_revision: u64,
}

impl TranscriptWindowQueue {
    pub(super) fn request(
        &mut self,
        range: Range<smelt_store::TranscriptRecordOffset>,
        semantic: bool,
        layout: u64,
    ) {
        if range.start >= range.end {
            return;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.semantic && !semantic)
        {
            return;
        }
        let next = PendingWindowLoad {
            range,
            semantic,
            layout,
        };
        if self.pending.as_ref() != Some(&next) {
            self.pending = Some(next);
            self.bump_revision();
        }
    }

    pub(super) fn take_request(
        &mut self,
        context_id: u64,
        store_address: Option<&TranscriptStoreAddress>,
        total_count: usize,
    ) -> Option<TranscriptWindowRequest> {
        let pending = self.pending.clone()?;
        if self.revision == self.dispatched_revision {
            return None;
        }
        let store_address = store_address?.clone();
        self.dispatched_revision = self.revision;
        Some(TranscriptWindowRequest {
            worker_generation: 0,
            context_id,
            store_address,
            total_count,
            load: pending,
        })
    }

    /// Whether `result` answers the load the document waits for.
    pub(super) fn awaits(&self, result: &TranscriptWindowLoadResult) -> bool {
        self.pending.as_ref() == Some(&result.load)
    }

    pub(super) fn complete(&mut self, result: &TranscriptWindowLoadResult) {
        if self.awaits(result) {
            self.pending = None;
        }
    }

    pub(super) fn pending(&self) -> Option<&PendingWindowLoad> {
        self.pending.as_ref()
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn cancel(&mut self) {
        if self.pending.take().is_some() {
            self.bump_revision();
        }
    }

    pub(super) fn redispatch(&mut self) {
        self.dispatched_revision = 0;
    }

    fn bump_revision(&mut self) {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("transcript window revision overflow");
    }
}

#[derive(Clone)]
pub(super) struct TranscriptWindowRequest {
    worker_generation: u64,
    pub(super) context_id: u64,
    pub(super) store_address: TranscriptStoreAddress,
    pub(super) total_count: usize,
    pub(super) load: PendingWindowLoad,
}

#[derive(Debug)]
pub struct TranscriptWindowLoadResult {
    worker_generation: u64,
    pub(super) context_id: u64,
    pub(super) load: PendingWindowLoad,
    /// `None` when the read failed.
    pub(super) window: Option<LoadedRecordWindow>,
    pub(super) duration_us: u64,
}

#[cfg(test)]
#[derive(Default)]
struct LoaderMetrics {
    retained_reader_count: AtomicU64,
    open_attempt_count: AtomicU64,
}

pub(super) struct TranscriptWindowLoader {
    worker: LatestWorker<TranscriptWindowRequest>,
    context_id: AtomicU64,
    #[cfg(test)]
    metrics: Arc<LoaderMetrics>,
}

impl TranscriptWindowLoader {
    pub(super) fn spawn(
        event_tx: tokio::sync::mpsc::UnboundedSender<crate::app::AppEvent>,
    ) -> Self {
        #[cfg(test)]
        let metrics = Arc::new(LoaderMetrics::default());
        #[cfg(test)]
        let worker_metrics = Arc::clone(&metrics);
        let worker = LatestWorker::start("smelt-transcript-window", move |mailbox| {
            loader_loop(
                mailbox,
                event_tx,
                #[cfg(test)]
                worker_metrics,
            )
        });
        Self {
            worker,
            context_id: AtomicU64::new(0),
            #[cfg(test)]
            metrics,
        }
    }

    pub(super) fn set_context(&self, context_id: u64) {
        if self.context_id.swap(context_id, Ordering::AcqRel) != context_id {
            self.worker.cancel();
        }
    }

    pub(super) fn request(&self, request: TranscriptWindowRequest) {
        self.set_context(request.context_id);
        self.worker.request(request);
    }

    pub(super) fn is_current(&self, result: &TranscriptWindowLoadResult) -> bool {
        self.context_id.load(Ordering::Acquire) == result.context_id
            && self.worker.is_current(result.worker_generation)
    }

    #[cfg(test)]
    pub(super) fn set_delay(&self, delay: std::time::Duration) {
        self.worker.set_delay(delay);
    }

    #[cfg(test)]
    pub(super) fn retained_reader_count(&self) -> usize {
        usize::try_from(self.metrics.retained_reader_count.load(Ordering::Acquire))
            .unwrap_or(usize::MAX)
    }

    #[cfg(test)]
    pub(super) fn open_attempt_count(&self) -> usize {
        usize::try_from(self.metrics.open_attempt_count.load(Ordering::Acquire))
            .unwrap_or(usize::MAX)
    }
}

fn loader_loop(
    mailbox: Arc<Mailbox<TranscriptWindowRequest>>,
    event_tx: tokio::sync::mpsc::UnboundedSender<crate::app::AppEvent>,
    #[cfg(test)] metrics: Arc<LoaderMetrics>,
) {
    let mut retained: Option<(TranscriptStoreAddress, smelt_store::SessionReader)> = None;
    while let Some((token, mut request)) = mailbox.recv() {
        request.worker_generation = token.generation;
        let started_at = Instant::now();
        if retained
            .as_ref()
            .is_none_or(|(address, _)| address != &request.store_address)
        {
            drop(retained.take());
            #[cfg(test)]
            metrics.retained_reader_count.store(0, Ordering::Release);
            #[cfg(test)]
            metrics.open_attempt_count.fetch_add(1, Ordering::AcqRel);
            if let Ok(reader) = request.store_address.reader() {
                retained = Some((request.store_address.clone(), reader));
                #[cfg(test)]
                metrics.retained_reader_count.store(1, Ordering::Release);
            }
        }
        let window = retained
            .as_ref()
            .and_then(|(_, reader)| read_window(reader, &request));
        if token.cancelled() {
            continue;
        }
        if send_result(&event_tx, load_result(request, window, started_at)).is_err() {
            break;
        }
    }
    drop(retained);
    #[cfg(test)]
    metrics.retained_reader_count.store(0, Ordering::Release);
}

pub(super) fn read_window(
    reader: &smelt_store::SessionReader,
    request: &TranscriptWindowRequest,
) -> Option<LoadedRecordWindow> {
    let range = &request.load.range;
    reader
        .transcript_record_slice_with_total(
            smelt_store::TranscriptRecordRange::new(range.start, range.end),
            request.total_count,
        )
        .ok()
        .and_then(LoadedRecordWindow::from_slice)
}

pub(super) fn load_result(
    request: TranscriptWindowRequest,
    window: Option<LoadedRecordWindow>,
    started_at: Instant,
) -> TranscriptWindowLoadResult {
    TranscriptWindowLoadResult {
        worker_generation: request.worker_generation,
        context_id: request.context_id,
        load: request.load,
        window,
        duration_us: u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
    }
}

fn send_result(
    event_tx: &tokio::sync::mpsc::UnboundedSender<crate::app::AppEvent>,
    result: TranscriptWindowLoadResult,
) -> Result<(), ()> {
    event_tx
        .send(crate::app::AppEvent::TranscriptWindowLoaded(Box::new(
            result,
        )))
        .map_err(|_| ())
}

/// Serves `request` on the calling thread, for tests that drive the document
/// without an app loop.
#[cfg(test)]
pub(super) fn execute_window_request_for_test(
    request: TranscriptWindowRequest,
) -> TranscriptWindowLoadResult {
    let started_at = Instant::now();
    let reader = request.store_address.reader().ok();
    let window = reader
        .as_ref()
        .and_then(|reader| read_window(reader, &request));
    load_result(request, window, started_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_store(root: &std::path::Path, marker: char) -> TranscriptStoreAddress {
        let session_id = marker.to_string().repeat(64);
        let mut session = smelt_core::session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.id.clone_from(&session_id);
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for index in 0..32 {
            transcript.push(smelt_transcript::transcript_model::Block::Text {
                content: format!("{marker} record {index}").into(),
            });
        }
        let storage = smelt_core::session::SessionStorage::new(root.to_path_buf());
        storage.save(&session).unwrap();
        let address = storage.address(session_id);
        crate::session_fixtures::write_transcript_record_suffix(
            &address,
            0,
            &transcript.history.block_records(),
        )
        .unwrap();
        address
    }

    fn window_request(
        context_id: u64,
        store_address: TranscriptStoreAddress,
        range: Range<usize>,
    ) -> TranscriptWindowRequest {
        TranscriptWindowRequest {
            worker_generation: 0,
            context_id,
            store_address,
            total_count: 32,
            load: PendingWindowLoad {
                range: smelt_store::TranscriptRecordOffset::new(range.start)
                    ..smelt_store::TranscriptRecordOffset::new(range.end),
                semantic: false,
                layout: 0,
            },
        }
    }

    fn receive_load(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<crate::app::AppEvent>,
    ) -> TranscriptWindowLoadResult {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match receiver.try_recv() {
                Ok(crate::app::AppEvent::TranscriptWindowLoaded(result)) => return *result,
                Ok(other) => panic!("unexpected app event: {other:?}"),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "window loader timed out");
                    thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("window loader disconnected")
                }
            }
        }
    }

    fn range(range: Range<usize>) -> Range<smelt_store::TranscriptRecordOffset> {
        smelt_store::TranscriptRecordOffset::new(range.start)
            ..smelt_store::TranscriptRecordOffset::new(range.end)
    }

    #[test]
    fn semantic_load_survives_a_following_viewport_load() {
        let mut queue = TranscriptWindowQueue::default();
        queue.request(range(4..36), true, 0);
        queue.request(range(168..200), false, 0);
        let address = TranscriptStoreAddress::new(
            smelt_store::Store::new("/tmp/smelt-window-test"),
            "session".to_owned(),
        );

        let request = queue.take_request(1, Some(&address), 200).unwrap();

        assert_eq!(request.load.range, range(4..36));
        assert!(request.load.semantic);
        assert!(queue.take_request(1, Some(&address), 200).is_none());
        queue.request(range(40..72), true, 0);
        assert_eq!(
            queue
                .take_request(1, Some(&address), 200)
                .unwrap()
                .load
                .range,
            range(40..72)
        );
    }

    #[test]
    fn a_window_load_reads_whole_records() {
        let root = tempfile::tempdir().unwrap();
        let address = seed_store(root.path(), 'e');
        let reader = address.reader().unwrap();

        let window = read_window(&reader, &window_request(1, address, 5..8)).unwrap();

        assert_eq!(window.range(), range(5..8));
        assert_eq!(window.total_count, 32);
        assert_eq!(
            window.records[0].record.block.raw_text().as_deref(),
            Some("e record 5")
        );
    }

    #[test]
    fn worker_supersedes_a_stale_disjoint_load() {
        let root = tempfile::tempdir().unwrap();
        let address = seed_store(root.path(), 'a');
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let loader = TranscriptWindowLoader::spawn(event_tx);
        loader.set_delay(std::time::Duration::from_millis(60));
        loader.request(window_request(7, address.clone(), 0..2));
        thread::sleep(std::time::Duration::from_millis(10));
        loader.request(window_request(7, address, 20..22));

        // A loaded scheduler can let the first read finish before the second
        // request lands; that result must then be stale.
        let result = loop {
            let result = receive_load(&mut event_rx);
            if loader.is_current(&result) {
                break result;
            }
            assert_eq!(result.load.range, range(0..2));
        };

        assert_eq!(result.load.range, range(20..22));
        thread::sleep(std::time::Duration::from_millis(80));
        assert!(matches!(
            event_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn worker_cancels_inflight_io_when_the_session_context_changes() {
        let first_root = tempfile::tempdir().unwrap();
        let second_root = tempfile::tempdir().unwrap();
        let first = seed_store(first_root.path(), 'b');
        let second = seed_store(second_root.path(), 'c');
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let loader = TranscriptWindowLoader::spawn(event_tx);
        loader.set_delay(std::time::Duration::from_millis(60));
        loader.request(window_request(11, first, 0..2));
        thread::sleep(std::time::Duration::from_millis(10));
        loader.request(window_request(12, second.clone(), 8..10));

        let result = receive_load(&mut event_rx);

        assert!(loader.is_current(&result));
        assert_eq!(result.context_id, 12);
        assert_eq!(result.load.range, range(8..10));
        assert_eq!(loader.retained_reader_count(), 1);
        assert_eq!(loader.open_attempt_count(), 1);
    }

    #[test]
    fn worker_reuses_one_reader_for_sequential_loads_from_one_store() {
        let root = tempfile::tempdir().unwrap();
        let address = seed_store(root.path(), 'd');
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let loader = TranscriptWindowLoader::spawn(event_tx);

        loader.request(window_request(19, address.clone(), 0..2));
        let first = receive_load(&mut event_rx);
        assert!(loader.is_current(&first));
        loader.request(window_request(19, address, 2..4));
        let second = receive_load(&mut event_rx);

        assert!(loader.is_current(&second));
        assert_eq!(loader.retained_reader_count(), 1);
        assert_eq!(loader.open_attempt_count(), 1);
        assert!(first.window.is_some());
        assert!(second.window.is_some());
    }

    #[test]
    fn worker_reports_failed_opens_and_releases_the_previous_reader() {
        let root = tempfile::tempdir().unwrap();
        let address = seed_store(root.path(), 'f');
        let missing = TranscriptStoreAddress::new(
            smelt_store::Store::new(root.path().join("missing")),
            "0".repeat(64),
        );
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let loader = TranscriptWindowLoader::spawn(event_tx);

        loader.request(window_request(23, address, 0..2));
        let first = receive_load(&mut event_rx);
        assert!(loader.is_current(&first));
        assert_eq!(loader.retained_reader_count(), 1);

        loader.request(window_request(23, missing, 2..4));
        let failed = receive_load(&mut event_rx);

        assert!(loader.is_current(&failed));
        assert!(failed.window.is_none());
        assert_eq!(loader.retained_reader_count(), 0);
        assert_eq!(loader.open_attempt_count(), 2);
    }
}
