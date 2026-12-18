use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use super::transcript::{LoadedTranscript, TranscriptDocument, TranscriptStoreAddress};
use super::transcript_record_loader::{TranscriptWindowLoadResult, TranscriptWindowRequest};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SessionPreviewRender {
    pub(crate) id: String,
    pub(crate) cache_key: String,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) buffer: crate::smelt_edit::BufId,
    pub(crate) window: Option<crate::smelt_edit::WinId>,
}

pub(crate) enum SessionPreviewRenderOutcome {
    Ready(crate::smelt_edit::MaterializedRows),
    Pending,
    Unavailable,
}

#[derive(Clone)]
struct ActiveSessionPreview {
    generation: u64,
    render: SessionPreviewRender,
    follow_tail: bool,
}

enum SessionPreviewWorkerOperation {
    Load {
        sessions: smelt_session::SessionStorage,
        id: String,
        width: u16,
        height: u16,
    },
    LoadWindow(TranscriptWindowRequest),
}

struct SessionPreviewWorkerRequest {
    worker_generation: u64,
    preview_generation: u64,
    operation: SessionPreviewWorkerOperation,
}

pub(crate) enum SessionPreviewWorkerOutcome {
    /// The session's tail, or `None` when it has no saved transcript.
    Loaded(Option<Box<LoadedTranscript>>),
    /// The session's store could not be read or decoded.
    Unreadable,
    WindowLoaded(Box<TranscriptWindowLoadResult>),
}

pub struct SessionPreviewWorkerResult {
    worker_generation: u64,
    preview_generation: u64,
    outcome: SessionPreviewWorkerOutcome,
}

impl std::fmt::Debug for SessionPreviewWorkerResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = match self.outcome {
            SessionPreviewWorkerOutcome::Loaded(Some(_)) => "loaded",
            SessionPreviewWorkerOutcome::Loaded(None) => "missing",
            SessionPreviewWorkerOutcome::Unreadable => "unreadable",
            SessionPreviewWorkerOutcome::WindowLoaded(_) => "window loaded",
        };
        f.debug_struct("SessionPreviewWorkerResult")
            .field("worker_generation", &self.worker_generation)
            .field("preview_generation", &self.preview_generation)
            .field("outcome", &outcome)
            .finish()
    }
}

#[derive(Default)]
struct SessionPreviewWorkerState {
    pending: Option<SessionPreviewWorkerRequest>,
    shutdown: bool,
}

struct SessionPreviewWorkerShared {
    state: Mutex<SessionPreviewWorkerState>,
    changed: Condvar,
    latest_generation: AtomicU64,
    #[cfg(test)]
    delay_ms: AtomicU64,
    #[cfg(test)]
    open_count: AtomicU64,
}

struct SessionPreviewWorker {
    shared: Arc<SessionPreviewWorkerShared>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SessionPreviewWorker {
    fn spawn(event_tx: tokio::sync::mpsc::UnboundedSender<super::AppEvent>) -> Self {
        let shared = Arc::new(SessionPreviewWorkerShared {
            state: Mutex::new(SessionPreviewWorkerState::default()),
            changed: Condvar::new(),
            latest_generation: AtomicU64::new(0),
            #[cfg(test)]
            delay_ms: AtomicU64::new(0),
            #[cfg(test)]
            open_count: AtomicU64::new(0),
        });
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("smelt-session-preview".into())
            .spawn(move || session_preview_worker_loop(worker_shared, event_tx))
            .expect("failed to spawn session preview worker");
        Self {
            shared,
            thread: Some(thread),
        }
    }

    fn request(&self, mut request: SessionPreviewWorkerRequest) {
        let generation = self.shared.latest_generation.fetch_add(1, Ordering::AcqRel) + 1;
        request.worker_generation = generation;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending = Some(request);
        self.shared.changed.notify_one();
    }

    fn cancel(&self) {
        self.shared.latest_generation.fetch_add(1, Ordering::AcqRel);
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending = None;
        self.shared.changed.notify_one();
    }

    fn is_current(&self, result: &SessionPreviewWorkerResult) -> bool {
        self.shared.latest_generation.load(Ordering::Acquire) == result.worker_generation
    }

    #[cfg(test)]
    fn set_delay(&self, delay: std::time::Duration) {
        self.shared.delay_ms.store(
            u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    #[cfg(test)]
    fn open_count(&self) -> u64 {
        self.shared.open_count.load(Ordering::Acquire)
    }
}

impl Drop for SessionPreviewWorker {
    fn drop(&mut self) {
        self.shared.latest_generation.fetch_add(1, Ordering::AcqRel);
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        state.pending = None;
        self.shared.changed.notify_one();
        drop(state);
        if let Some(thread) = self.thread.take() {
            super::join_background_worker(thread);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionPreviewBindingState {
    Loading,
    Ready,
    Unavailable,
}

#[derive(Clone)]
struct SessionPreviewBinding {
    render: SessionPreviewRender,
    projected_width: Option<u16>,
    state: SessionPreviewBindingState,
    /// The window shows the end of the transcript, so a resize or new output
    /// keeps showing it.
    at_tail: bool,
}

/// What a live agent preview's history records were built from.
struct LiveHistory {
    session: String,
    revision: u64,
    task: String,
}

impl LiveHistory {
    fn of(child: &smelt_core::agents::Agent) -> Self {
        Self {
            session: child.session.id.clone(),
            revision: child.history_revision,
            task: child.info.task.clone(),
        }
    }

    fn is_for(&self, child: &smelt_core::agents::Agent) -> bool {
        self.session == child.session.id
            && self.revision == child.history_revision
            && self.task == child.info.task
    }
}

#[derive(Default)]
pub(super) struct SessionPreviewRuntime {
    worker: Option<SessionPreviewWorker>,
    active: Option<ActiveSessionPreview>,
    binding: Option<SessionPreviewBinding>,
    next_generation: u64,
    live_revision: Option<(String, u64)>,
    live_history: Option<LiveHistory>,
    live_history_records: usize,
}

impl SessionPreviewRuntime {
    fn begin(&mut self, render: SessionPreviewRender) -> ActiveSessionPreview {
        if let Some(worker) = self.worker.as_ref() {
            worker.cancel();
        }
        let binding_changed = self.binding.as_ref().is_none_or(|binding| {
            binding.render.cache_key != render.cache_key
                || binding.render.buffer != render.buffer
                || binding.render.window != render.window
        });
        let (projected_width, state, at_tail) =
            self.binding.as_ref().filter(|_| !binding_changed).map_or(
                (None, SessionPreviewBindingState::Loading, true),
                |binding| (binding.projected_width, binding.state, binding.at_tail),
            );
        self.binding = Some(SessionPreviewBinding {
            render: render.clone(),
            projected_width,
            state,
            at_tail,
        });
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .expect("session preview generation overflow");
        let follow_tail = at_tail || render.window.is_none();
        let active = ActiveSessionPreview {
            generation: self.next_generation,
            render,
            follow_tail,
        };
        self.active = Some(active.clone());
        active
    }

    fn is_ready(&self) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| binding.state == SessionPreviewBindingState::Ready)
    }

    fn is_ready_for(&self, window: crate::smelt_edit::WinId) -> bool {
        self.binding.as_ref().is_some_and(|binding| {
            binding.render.window == Some(window)
                && binding.state == SessionPreviewBindingState::Ready
        })
    }

    fn set_binding_state(&mut self, cache_key: &str, state: SessionPreviewBindingState) {
        if let Some(binding) = self
            .binding
            .as_mut()
            .filter(|binding| binding.render.cache_key == cache_key)
        {
            binding.state = state;
        }
    }

    fn bound_window(&self) -> Option<crate::smelt_edit::WinId> {
        self.binding.as_ref()?.render.window
    }

    fn cache_key_for_window(&self, window: crate::smelt_edit::WinId) -> Option<&str> {
        self.binding
            .as_ref()
            .filter(|binding| binding.render.window == Some(window))
            .map(|binding| binding.render.cache_key.as_str())
    }

    fn render_for_window(&self, window: crate::smelt_edit::WinId) -> Option<SessionPreviewRender> {
        self.binding
            .as_ref()
            .filter(|binding| binding.render.window == Some(window))
            .map(|binding| binding.render.clone())
    }

    fn projected_width(&self, cache_key: &str) -> Option<u16> {
        self.binding
            .as_ref()
            .filter(|binding| binding.render.cache_key == cache_key)
            .and_then(|binding| binding.projected_width)
    }

    fn set_projected_width(&mut self, cache_key: &str, width: u16) {
        if let Some(binding) = self
            .binding
            .as_mut()
            .filter(|binding| binding.render.cache_key == cache_key)
        {
            binding.projected_width = Some(width);
        }
    }

    fn set_at_tail(&mut self, cache_key: &str, at_tail: bool) {
        if let Some(binding) = self
            .binding
            .as_mut()
            .filter(|binding| binding.render.cache_key == cache_key)
        {
            binding.at_tail = at_tail;
        }
    }

    fn active_for(&self, cache_key: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.render.cache_key == cache_key)
    }

    fn request(
        &mut self,
        event_tx: tokio::sync::mpsc::UnboundedSender<super::AppEvent>,
        preview_generation: u64,
        operation: SessionPreviewWorkerOperation,
    ) {
        let worker = self
            .worker
            .get_or_insert_with(|| SessionPreviewWorker::spawn(event_tx));
        worker.request(SessionPreviewWorkerRequest {
            worker_generation: 0,
            preview_generation,
            operation,
        });
    }

    fn finish(&mut self, generation: u64) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.generation == generation)
        {
            self.active = None;
        }
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn is_pending(&self) -> bool {
        self.active.is_some()
    }
}

fn session_preview_worker_loop(
    shared: Arc<SessionPreviewWorkerShared>,
    event_tx: tokio::sync::mpsc::UnboundedSender<super::AppEvent>,
) {
    let mut retained_reader: Option<(TranscriptStoreAddress, smelt_store::SessionReader)> = None;
    loop {
        let request = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.pending.is_none() && !state.shutdown {
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if state.shutdown {
                return;
            }
            state
                .pending
                .take()
                .expect("pending session preview request")
        };
        let cancelled =
            || shared.latest_generation.load(Ordering::Acquire) != request.worker_generation;
        #[cfg(test)]
        {
            let mut remaining = shared.delay_ms.load(Ordering::Acquire);
            while remaining > 0 {
                if cancelled() {
                    break;
                }
                let sleep_ms = remaining.min(5);
                thread::sleep(std::time::Duration::from_millis(sleep_ms));
                remaining -= sleep_ms;
            }
        }
        if cancelled() {
            continue;
        }

        #[cfg(test)]
        let retained_address_before = retained_reader.as_ref().map(|(address, _)| address.clone());
        let outcome = match request.operation {
            SessionPreviewWorkerOperation::Load {
                sessions,
                id,
                width,
                height,
            } => match load_session_preview(
                &sessions,
                &id,
                width,
                height,
                &mut retained_reader,
                &cancelled,
            ) {
                Ok(loaded) => SessionPreviewWorkerOutcome::Loaded(loaded.map(Box::new)),
                Err(PreviewUnreadable) => SessionPreviewWorkerOutcome::Unreadable,
            },
            SessionPreviewWorkerOperation::LoadWindow(request) => {
                let started_at = Instant::now();
                let needs_open = retained_reader
                    .as_ref()
                    .is_none_or(|(address, _)| address != &request.store_address);
                if needs_open {
                    retained_reader = request
                        .store_address
                        .reader()
                        .ok()
                        .map(|reader| (request.store_address.clone(), reader));
                }
                let window = retained_reader
                    .as_ref()
                    .filter(|(address, _)| address == &request.store_address)
                    .and_then(|(_, reader)| {
                        super::transcript_record_loader::read_window(reader, &request)
                    });
                SessionPreviewWorkerOutcome::WindowLoaded(Box::new(
                    super::transcript_record_loader::load_result(request, window, started_at),
                ))
            }
        };
        #[cfg(test)]
        if retained_reader.as_ref().map(|(address, _)| address) != retained_address_before.as_ref()
            && retained_reader.is_some()
        {
            shared.open_count.fetch_add(1, Ordering::AcqRel);
        }
        if cancelled() {
            continue;
        }
        if event_tx
            .send(super::AppEvent::SessionPreviewCompleted(
                SessionPreviewWorkerResult {
                    worker_generation: request.worker_generation,
                    preview_generation: request.preview_generation,
                    outcome,
                },
            ))
            .is_err()
        {
            return;
        }
    }
}

/// A session whose store exists but cannot be read or decoded.
struct PreviewUnreadable;

/// The tail of session `id`, or `None` when it is missing, has no saved
/// transcript, or the load was cancelled.
fn load_session_preview(
    sessions: &smelt_session::SessionStorage,
    id: &str,
    width: u16,
    height: u16,
    retained_reader: &mut Option<(TranscriptStoreAddress, smelt_store::SessionReader)>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<LoadedTranscript>, PreviewUnreadable> {
    let Ok(address) = sessions.resolve(id) else {
        return Ok(None);
    };
    if cancelled() {
        return Ok(None);
    }
    let needs_open = retained_reader
        .as_ref()
        .is_none_or(|(current, _)| current != &address);
    if needs_open {
        let reader = address.reader().map_err(|_| PreviewUnreadable)?;
        *retained_reader = Some((address.clone(), reader));
    }
    let Some((_, reader)) = retained_reader.as_ref() else {
        return Ok(None);
    };
    let total_count = reader
        .head()
        .map_err(|_| PreviewUnreadable)?
        .transcript_record_count
        .as_usize();
    if total_count == 0 {
        return Ok(None);
    }
    let target_rows = super::transcript::record_tail_target_rows(height);
    let slice = reader
        .transcript_tail_for_rows_with_total(total_count, width, target_rows)
        .map_err(|_| PreviewUnreadable)?;
    if cancelled() {
        return Ok(None);
    }
    LoadedTranscript::from_record_slice(slice, address)
        .map(Some)
        .ok_or(PreviewUnreadable)
}

impl super::TuiApp {
    pub(crate) fn render_session_preview(
        &mut self,
        request: SessionPreviewRender,
    ) -> SessionPreviewRenderOutcome {
        // Restarting the same load would only delay it.
        if self
            .session_preview
            .active
            .as_ref()
            .is_some_and(|active| active.render == request)
        {
            return SessionPreviewRenderOutcome::Pending;
        }
        let mut active = self.session_preview.begin(request);
        // Following new output would move the text being selected.
        if active
            .render
            .window
            .and_then(|window| self.ui.win(window))
            .is_some_and(|window| window.selection_active())
            && self.session_preview.is_ready()
        {
            active.follow_tail = false;
        }
        let mut cached = self
            .conversation
            .take_resume_preview(&active.render.cache_key);
        if let Some(child) = self.core.agents.by_session(&active.render.id) {
            let revision = (child.session.id.clone(), child.revision);
            if self.session_preview.live_revision.as_ref() != Some(&revision) || cached.is_none() {
                if !self
                    .session_preview
                    .live_history
                    .as_ref()
                    .is_some_and(|built| built.is_for(child))
                    || cached.is_none()
                {
                    let transcript = super::history::build_agent_transcript(
                        &self.lua,
                        &child.info.task,
                        &child.session,
                    );
                    self.session_preview.live_history_records = transcript.history.record_count();
                    cached = Some(TranscriptDocument::from_transcript(transcript));
                    self.session_preview.live_history = Some(LiveHistory::of(child));
                }
                let transcript = cached.as_mut().expect("live history is materialized");
                transcript.truncate_records(self.session_preview.live_history_records);
                if !child.streaming_reasoning.is_empty() {
                    transcript.push(smelt_core::Block::Thinking {
                        title: None,
                        summary_titles: Vec::new(),
                        content: child.streaming_reasoning.clone().into(),
                        kind: protocol::ReasoningKind::Raw,
                    });
                }
                if !child.streaming_text.is_empty() {
                    transcript.push(smelt_core::Block::Text {
                        content: child.streaming_text.clone().into(),
                    });
                }
                for tool in &child.live_tools {
                    transcript.push_tool_call(
                        smelt_core::Block::ToolCall {
                            call_id: tool.call_id.clone(),
                            name: tool.name.clone(),
                            summary: self.lua.tool_summary(&tool.name, &tool.args),
                            args: tool.args.clone().into(),
                        },
                        tool.state.clone(),
                    );
                }
                if let Some(error) = &child.info.error {
                    transcript.push(smelt_core::Block::Text {
                        content: format!("Agent: {error}").into(),
                    });
                }
                self.session_preview.live_revision = Some(revision);
            }
        }
        smelt_perf::perf::record_value(
            "session:render_preview_into:cache_hit",
            u64::from(cached.is_some()),
        );
        if let Some(view) = cached {
            let outcome = self.continue_session_preview(active.clone(), view);
            if matches!(outcome, SessionPreviewRenderOutcome::Unavailable) {
                self.install_unavailable_session_preview(&active);
            }
            return outcome;
        }

        // Another session's preview stays blank until this one loads, which
        // is usually too quick for a message to read.
        if active.follow_tail {
            self.install_session_preview_message(&active, vec![String::new()]);
        }
        self.request_session_preview_worker(
            active.generation,
            SessionPreviewWorkerOperation::Load {
                sessions: self.conversation.open().sessions().clone(),
                id: active.render.id.clone(),
                width: active.render.width,
                height: active.render.height,
            },
        );
        SessionPreviewRenderOutcome::Pending
    }

    fn continue_session_preview(
        &mut self,
        active: ActiveSessionPreview,
        mut view: TranscriptDocument,
    ) -> SessionPreviewRenderOutcome {
        let inline_options = self.inline_options();
        let theme = self.ui.theme().clone();
        let execution = self.lua.execution();
        view.set_inline_options(inline_options);
        if active.follow_tail {
            view.set_pending_scroll_intent(
                crate::app::transcript_scroll_trace::TranscriptScrollIntent::Tail,
            );
        }
        let fallback_scroll_top = active
            .render
            .window
            .and_then(|window| self.ui.win(window))
            .map(|window| window.scroll_top())
            .unwrap_or_default();
        let previous_width = self
            .session_preview
            .projected_width(&active.render.cache_key);
        let plan = match view.plan_viewport_projection_measured(
            &execution,
            active.render.width,
            crate::app::transcript::TranscriptViewportProjectionInput {
                fallback_scroll_top,
                follow_tail: active.follow_tail,
                width_changed: previous_width.is_some_and(|width| width != active.render.width),
                previous_width,
            },
            active.render.height,
        ) {
            Ok(plan) => plan,
            Err(_) => {
                let request = view.take_pending_window_request_for_preview();
                self.conversation
                    .store_resume_preview(active.render.cache_key.clone(), view);
                if let Some(request) = request {
                    self.session_preview.active = Some(active.clone());
                    self.request_session_preview_worker(
                        active.generation,
                        SessionPreviewWorkerOperation::LoadWindow(request),
                    );
                    return SessionPreviewRenderOutcome::Pending;
                }
                self.session_preview.finish(active.generation);
                return SessionPreviewRenderOutcome::Unavailable;
            }
        };
        let (applied, backing_lines_tick) = {
            let Some(target) = self.ui.buf_mut(active.render.buffer) else {
                self.session_preview.finish(active.generation);
                self.conversation
                    .store_resume_preview(active.render.cache_key, view);
                return SessionPreviewRenderOutcome::Pending;
            };
            view.take_pending_projection_restore();
            let applied = view.project_applied_viewport(&execution, target, &theme, plan);
            (applied, target.lines_tick())
        };
        let output = applied.materialized_rows;
        if let Some(window) = active
            .render
            .window
            .and_then(|window| self.ui.win_mut(window))
        {
            window.apply_materialized_rows_at_tick(output, backing_lines_tick);
            window.apply_projected_scroll(output.clamped_scroll, applied.scroll_state);
        }
        self.session_preview
            .set_projected_width(&active.render.cache_key, active.render.width);
        self.session_preview.set_at_tail(
            &active.render.cache_key,
            output.clamped_scroll
                >= crate::smelt_edit::tail_scroll_top(output.total_rows, active.render.height),
        );
        self.session_preview
            .set_binding_state(&active.render.cache_key, SessionPreviewBindingState::Ready);
        self.conversation
            .store_resume_preview(active.render.cache_key, view);
        self.session_preview.finish(active.generation);
        SessionPreviewRenderOutcome::Ready(output)
    }

    pub(crate) fn session_preview_is_attached_to(&self, window: crate::smelt_edit::WinId) -> bool {
        self.session_preview.is_ready_for(window)
            && self.ui.win(window).is_some_and(|window| {
                self.ui
                    .buf(window.buf)
                    .is_some_and(|buffer| window.has_current_materialized_rows(buffer))
            })
    }

    pub(crate) fn with_session_preview_display_document<R>(
        &mut self,
        window: crate::smelt_edit::WinId,
        f: impl FnOnce(&mut dyn crate::smelt_edit::DisplayDocument) -> R,
    ) -> Option<R> {
        let render = self.session_preview.render_for_window(window)?;
        let mut view = self.conversation.take_resume_preview(&render.cache_key)?;
        let mut document = super::transcript::TranscriptDisplayDocument::new(
            &mut view,
            &self.lua,
            render.width,
            self.ui.theme(),
        );
        let result = f(&mut document);
        self.conversation
            .store_resume_preview(render.cache_key, view);
        Some(result)
    }

    pub(crate) fn session_preview_window(&self) -> Option<crate::smelt_edit::WinId> {
        self.session_preview.bound_window()
    }

    pub(crate) fn session_preview_document(
        &self,
        window: crate::smelt_edit::WinId,
    ) -> Option<&super::transcript::TranscriptDocument> {
        let cache_key = self.session_preview.cache_key_for_window(window)?;
        self.conversation.resume_preview(cache_key)
    }

    pub(crate) fn navigate_session_preview(
        &mut self,
        window: crate::smelt_edit::WinId,
        intent: crate::app::transcript_scroll_trace::TranscriptScrollIntent,
    ) -> bool {
        if !self.session_preview_is_attached_to(window) {
            return false;
        }
        let Some(render) = self.session_preview.render_for_window(window) else {
            return false;
        };
        let Some(mut view) = self.conversation.take_resume_preview(&render.cache_key) else {
            return self.session_preview.active_for(&render.cache_key);
        };
        // The projection reports where the move ends up.
        self.session_preview.set_at_tail(&render.cache_key, false);
        view.set_pending_scroll_intent(intent);
        self.conversation
            .store_resume_preview(render.cache_key.clone(), view);
        if self.session_preview.active_for(&render.cache_key) {
            return true;
        }

        let active = self.session_preview.begin(render);
        let Some(view) = self
            .conversation
            .take_resume_preview(&active.render.cache_key)
        else {
            self.session_preview.finish(active.generation);
            return true;
        };
        let outcome = self.continue_session_preview(active.clone(), view);
        if matches!(outcome, SessionPreviewRenderOutcome::Unavailable) {
            self.install_unavailable_session_preview(&active);
        }
        true
    }

    fn request_session_preview_worker(
        &mut self,
        preview_generation: u64,
        operation: SessionPreviewWorkerOperation,
    ) {
        let event_tx = self.platform.app_event_sender();
        self.session_preview
            .request(event_tx, preview_generation, operation);
    }

    pub(super) fn handle_session_preview_worker_result(
        &mut self,
        result: SessionPreviewWorkerResult,
    ) {
        if !self
            .session_preview
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_current(&result))
        {
            return;
        }
        let Some(active) = self.session_preview.active.clone() else {
            return;
        };
        if active.generation != result.preview_generation {
            return;
        }

        let outcome = match result.outcome {
            SessionPreviewWorkerOutcome::Loaded(Some(loaded)) => self.continue_session_preview(
                active.clone(),
                TranscriptDocument::from_deferred_loaded_transcript(*loaded),
            ),
            SessionPreviewWorkerOutcome::Loaded(None) => {
                self.session_preview.finish(active.generation);
                self.session_preview.set_binding_state(
                    &active.render.cache_key,
                    SessionPreviewBindingState::Unavailable,
                );
                self.install_session_preview_message(&active, vec!["  (session missing)".into()]);
                self.request_session_preview_redraw();
                return;
            }
            SessionPreviewWorkerOutcome::Unreadable => {
                self.session_preview.finish(active.generation);
                self.install_unavailable_session_preview(&active);
                self.request_session_preview_redraw();
                return;
            }
            SessionPreviewWorkerOutcome::WindowLoaded(loaded) => {
                let loaded = *loaded;
                let complete = loaded.window.is_some();
                let Some(mut view) = self
                    .conversation
                    .take_resume_preview(&active.render.cache_key)
                else {
                    self.session_preview.finish(active.generation);
                    return;
                };
                view.install_window_load(loaded);
                if !complete {
                    self.conversation
                        .store_resume_preview(active.render.cache_key.clone(), view);
                    self.session_preview.finish(active.generation);
                    self.install_unavailable_session_preview(&active);
                    self.request_session_preview_redraw();
                    return;
                }
                self.continue_session_preview(active.clone(), view)
            }
        };

        match outcome {
            SessionPreviewRenderOutcome::Ready(_) => self.request_session_preview_redraw(),
            SessionPreviewRenderOutcome::Pending => {}
            SessionPreviewRenderOutcome::Unavailable => {
                self.install_unavailable_session_preview(&active);
                self.request_session_preview_redraw();
            }
        }
    }

    fn install_unavailable_session_preview(&mut self, active: &ActiveSessionPreview) {
        self.session_preview.set_binding_state(
            &active.render.cache_key,
            SessionPreviewBindingState::Unavailable,
        );
        self.install_session_preview_message(
            active,
            vec![
                "  (session preview unavailable)".into(),
                String::new(),
                "  persisted content could not be loaded".into(),
            ],
        );
    }

    fn install_session_preview_message(
        &mut self,
        active: &ActiveSessionPreview,
        lines: Vec<String>,
    ) {
        if let Some(buffer) = self.ui.buf_mut(active.render.buffer) {
            buffer.set_all_lines(lines);
        }
        if let Some(window) = active
            .render
            .window
            .and_then(|window| self.ui.win_mut(window))
        {
            window.clear_materialized_rows();
            window.pin_scroll(0);
        }
    }

    fn request_session_preview_redraw(&mut self) {
        self.ui.force_redraw();
        self.request_urgent_render();
    }

    #[cfg(any(test, feature = "harness"))]
    pub(super) fn session_preview_is_pending(&self) -> bool {
        self.session_preview.is_pending()
    }

    #[cfg(test)]
    pub(super) fn delay_session_preview_loads(&mut self, delay: std::time::Duration) {
        let event_tx = self.platform.app_event_sender();
        self.session_preview
            .worker
            .get_or_insert_with(|| SessionPreviewWorker::spawn(event_tx))
            .set_delay(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_binding(cache_key: &str, width: u16) -> SessionPreviewRender {
        SessionPreviewRender {
            id: cache_key.into(),
            cache_key: cache_key.into(),
            width,
            height: 20,
            buffer: crate::smelt_edit::BufId(1),
            window: Some(crate::smelt_edit::WinId(2)),
        }
    }

    #[test]
    fn binding_controls_readiness_and_tail_following() {
        let mut runtime = SessionPreviewRuntime::default();

        let initial = runtime.begin(render_binding("first", 80));
        assert!(initial.follow_tail);
        assert!(!runtime.is_ready_for(crate::smelt_edit::WinId(2)));

        runtime.set_binding_state("first", SessionPreviewBindingState::Ready);
        assert!(runtime.is_ready_for(crate::smelt_edit::WinId(2)));
        let resized = runtime.begin(render_binding("first", 120));
        assert!(resized.follow_tail);
        runtime.set_at_tail("first", false);
        let scrolled_up = runtime.begin(render_binding("first", 100));
        assert!(!scrolled_up.follow_tail);
        assert!(runtime.is_ready_for(crate::smelt_edit::WinId(2)));

        let replacement = runtime.begin(render_binding("second", 120));
        assert!(replacement.follow_tail);
        assert!(!runtime.is_ready_for(crate::smelt_edit::WinId(2)));
    }

    fn seed_session(
        state_root: &std::path::Path,
        marker: char,
    ) -> (smelt_session::SessionStorage, String) {
        let storage = smelt_session::SessionStorage::new(state_root.to_path_buf());
        let session_id = marker.to_string().repeat(64);
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.id.clone_from(&session_id);
        storage.save(&session).expect("save preview session");
        let address = storage.address(session_id.clone());
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for index in 0..64 {
            transcript.push(smelt_transcript::transcript_model::Block::Text {
                content: format!("{marker} preview record {index}").into(),
            });
        }
        crate::session_fixtures::write_transcript_record_suffix(
            &address,
            0,
            &transcript.history.block_records(),
        )
        .expect("persist preview transcript");
        (storage, session_id)
    }

    fn load_request(
        preview_generation: u64,
        sessions: smelt_session::SessionStorage,
        id: String,
        width: u16,
        height: u16,
    ) -> SessionPreviewWorkerRequest {
        SessionPreviewWorkerRequest {
            worker_generation: 0,
            preview_generation,
            operation: SessionPreviewWorkerOperation::Load {
                sessions,
                id,
                width,
                height,
            },
        }
    }

    fn receive_preview_event(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<super::super::AppEvent>,
    ) -> SessionPreviewWorkerResult {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match receiver.try_recv() {
                Ok(super::super::AppEvent::SessionPreviewCompleted(result)) => return result,
                Ok(other) => panic!("unexpected app event: {other:?}"),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < deadline,
                        "session preview worker timed out"
                    );
                    thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    panic!("session preview worker disconnected")
                }
            }
        }
    }

    #[test]
    fn worker_rejects_a_session_without_transcript_records() {
        let root = tempfile::tempdir().expect("preview state root");
        let storage = smelt_session::SessionStorage::new(root.path().to_path_buf());
        let session_id = "f".repeat(64);
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.id.clone_from(&session_id);
        storage.save(&session).expect("save recordless session");
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = SessionPreviewWorker::spawn(event_tx);

        worker.request(load_request(1, storage, session_id, 80, 20));
        let result = receive_preview_event(&mut event_rx);

        assert!(matches!(
            result.outcome,
            SessionPreviewWorkerOutcome::Loaded(None)
        ));
    }

    #[test]
    fn worker_supersedes_a_stale_preview_selection() {
        let root = tempfile::tempdir().expect("preview state root");
        let (first_storage, first_id) = seed_session(&root.path().join("first"), 'a');
        let (second_storage, second_id) = seed_session(&root.path().join("second"), 'b');
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = SessionPreviewWorker::spawn(event_tx);
        worker.set_delay(std::time::Duration::from_millis(60));
        worker.request(load_request(1, first_storage, first_id, 80, 20));
        thread::sleep(std::time::Duration::from_millis(10));
        worker.request(load_request(2, second_storage, second_id.clone(), 80, 20));

        let result = receive_preview_event(&mut event_rx);

        assert!(worker.is_current(&result));
        assert_eq!(result.preview_generation, 2);
        let SessionPreviewWorkerOutcome::Loaded(Some(loaded)) = result.outcome else {
            panic!("latest preview selection did not load")
        };
        assert_eq!(
            loaded
                .store_address
                .as_ref()
                .map(|address| &address.session_id),
            Some(&second_id)
        );
        thread::sleep(std::time::Duration::from_millis(80));
        assert!(matches!(
            event_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn worker_supersedes_a_stale_preview_resize() {
        let root = tempfile::tempdir().expect("preview state root");
        let (storage, session_id) = seed_session(root.path(), 'c');
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = SessionPreviewWorker::spawn(event_tx);
        worker.set_delay(std::time::Duration::from_millis(60));
        worker.request(load_request(7, storage.clone(), session_id.clone(), 24, 4));
        thread::sleep(std::time::Duration::from_millis(10));
        worker.request(load_request(8, storage, session_id, 120, 40));

        let result = receive_preview_event(&mut event_rx);

        assert!(worker.is_current(&result));
        assert_eq!(result.preview_generation, 8);
        assert!(matches!(
            result.outcome,
            SessionPreviewWorkerOutcome::Loaded(Some(_))
        ));
        thread::sleep(std::time::Duration::from_millis(80));
        assert!(matches!(
            event_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn worker_reuses_one_reader_for_sequential_requests_to_one_session() {
        let root = tempfile::tempdir().expect("preview state root");
        let (storage, session_id) = seed_session(root.path(), 'd');
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = SessionPreviewWorker::spawn(event_tx);

        worker.request(load_request(
            11,
            storage.clone(),
            session_id.clone(),
            80,
            20,
        ));
        let first = receive_preview_event(&mut event_rx);
        assert!(worker.is_current(&first));
        worker.request(load_request(12, storage, session_id, 100, 30));
        let second = receive_preview_event(&mut event_rx);

        assert!(worker.is_current(&second));
        assert_eq!(worker.open_count(), 1);
        assert!(matches!(
            first.outcome,
            SessionPreviewWorkerOutcome::Loaded(Some(_))
        ));
        assert!(matches!(
            second.outcome,
            SessionPreviewWorkerOutcome::Loaded(Some(_))
        ));
    }
}
