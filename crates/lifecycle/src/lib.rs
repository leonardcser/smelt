//! How a part of smelt, its session or its UI, runs the user's config: launch,
//! reload and cwd changes all load a fresh Lua generation, which replaces the
//! running one only once it loaded without an error.
//!
//! Reloads and cwd changes are [`LuaTransition`] requests. Every source
//! (`/reload`, the config watcher, `smelt.session.switch_cwd`, a model tool, a
//! renamed process cwd) merges its request into the one pending transition,
//! which has one preparation, one staleness key and one safe point.

pub mod auto_reload;
pub mod exit;
pub mod signals;
pub mod startup;
mod transition;
mod workspace;

pub use auto_reload::{AutoReload, WatchPaths};
pub use transition::{CwdCause, CwdChange, LuaTransition, ReloadScope};
pub use workspace::ProjectPreparation;
pub use workspace::{PreparedProject, Workspace};

use smelt_core::lua::{
    BringUpKind, CandidateInputs, LoadSource, LuaBringUpError, LuaCandidate, LuaDesiredState,
    LuaGeneration, PartRuntime as _,
};
use smelt_core::managed_models::ManagedModels;
use smelt_core::part::Part;
use smelt_core::prompt_inputs::PromptInputs;
use smelt_core::signals::{GenerationEvent, NoticeInvalidation, NotificationOperation};
use smelt_core::{RuntimeInputs, RuntimeSelections, RuntimeState};
use smelt_worktree::ProjectContext;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::sync::Arc;
use transition::BringUp;
use workspace::{LuaInputs, LuaPreparation, StagedCwd};

/// Budgeted Lua pumps a retiring generation gets to finish its queued work.
const SETTLE_PUMPS: usize = 16;

/// What a prepared input set was prepared for. A preparation whose key no
/// longer matches the pending transition is restarted.
#[derive(Clone, PartialEq, Eq)]
struct PreparationKey {
    target: PathBuf,
    refresh_agent_inputs: bool,
}

struct Pending<O> {
    transition: LuaTransition<O>,
    preparation: Option<(PreparationKey, LuaPreparation)>,
}

/// Where a part works and what it is about to load its config again for.
pub struct Lifecycle<O> {
    pub workspace: Workspace,
    pub auto_reload: AutoReload,
    startup_selections: RuntimeSelections,
    ignored_options: Option<String>,
    pending: Option<Pending<O>>,
    reconcile: bool,
}

impl<O> Lifecycle<O> {
    pub fn new(
        workspace: Workspace,
        auto_reload: AutoReload,
        startup_selections: RuntimeSelections,
    ) -> Self {
        Self {
            workspace,
            auto_reload,
            startup_selections,
            ignored_options: None,
            pending: None,
            reconcile: false,
        }
    }

    /// Why the config cannot satisfy the options of the command line, which
    /// this process therefore runs without.
    pub fn ignored_options(&self) -> Option<&str> {
        self.ignored_options.as_deref()
    }

    pub fn transition(&self) -> Option<&LuaTransition<O>> {
        self.pending.as_ref().map(|pending| &pending.transition)
    }

    /// Merges `transition` into the pending one. Returns the cwd change it
    /// replaces, for which nothing keeps waiting.
    pub fn request(&mut self, transition: LuaTransition<O>) -> Option<CwdChange<O>> {
        match &mut self.pending {
            Some(pending) => pending.transition.merge(transition),
            None => {
                self.pending = Some(Pending {
                    transition,
                    preparation: None,
                });
                None
            }
        }
    }

    fn take_transition(&mut self) -> Option<LuaTransition<O>> {
        self.pending.take().map(|pending| pending.transition)
    }

    pub fn cwd_change(&self) -> Option<&CwdChange<O>> {
        self.transition()?.cwd.as_ref()
    }

    pub fn cwd_change_mut(&mut self) -> Option<&mut CwdChange<O>> {
        self.pending.as_mut()?.transition.cwd.as_mut()
    }

    /// Takes the pending cwd change, keeping a reload merged into it.
    pub fn take_cwd_change(&mut self) -> Option<CwdChange<O>> {
        let pending = self.pending.as_mut()?;
        let change = pending.transition.cwd.take();
        if pending.transition.is_empty() {
            self.pending = None;
        }
        change
    }

    /// Resolves the declarations of the running config again at the next pass:
    /// Lua changed them.
    pub fn schedule_reconcile(&mut self) {
        self.reconcile = true;
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn reconcile_pending(&self) -> bool {
        self.reconcile
    }
}

/// A [`Part`] that runs the user's config, and what it does around the steps
/// that every part has in common.
pub trait Configured: Part {
    /// Who waits for a cwd change.
    type CwdOwner;
    /// What a candidate generation declares outside its VM. It shows once the
    /// generation commits.
    type Staged;

    fn lifecycle(&self) -> &Lifecycle<Self::CwdOwner>;
    fn lifecycle_mut(&mut self) -> &mut Lifecycle<Self::CwdOwner>;

    /// Whether `transition` can commit now. A generation swap retires every
    /// Lua callback, so nothing may wait for the user's answer.
    fn is_safe_point(&self, transition: &LuaTransition<Self::CwdOwner>) -> bool;

    /// Loads `candidate` with this part lent to it.
    fn load(
        &mut self,
        candidate: LuaCandidate<Self::Runtime>,
    ) -> (
        Result<LuaGeneration<Self::Runtime>, LuaBringUpError>,
        Self::Staged,
    );

    /// Lets go of what the retiring generation would never finish.
    fn before_retiring(&mut self, _kind: BringUpKind) {}

    /// Makes `generation` the running one with [`commit_generation`], and
    /// shows what it staged.
    fn commit(&mut self, generation: LuaGeneration<Self::Runtime>, staged: Self::Staged);

    /// The managed models that the config is resolved with.
    fn managed_models(&self) -> ManagedModels {
        ManagedModels::empty()
    }

    /// Installs what the config resolved to, with [`install_config`]. At
    /// `launch` it is the first one.
    fn install_runtime(
        &mut self,
        runtime: RuntimeState,
        managed_models: ManagedModels,
        project: ProjectContext,
        launch: bool,
    );

    /// Brings what runs off the settings up to date. `old` are the previous
    /// ones.
    fn settings_changed(&mut self, old: &smelt_core::config::ResolvedSettings);

    /// Brings what runs off the runtime up to date. `refresh` asks the
    /// providers about the model again.
    fn runtime_installed(&mut self, refresh: bool);

    /// The part works in another directory now.
    fn cwd_changed(&mut self, _cause: CwdCause) {}

    /// What the agent is told, if this part runs one. It is read again with a
    /// full reload and a cwd change.
    fn prompt_inputs(&self) -> Option<&PromptInputs> {
        None
    }

    /// Installs `inputs`, which were read again, after a cwd change if there
    /// is a cause.
    fn prompt_inputs_changed(&mut self, _inputs: PromptInputs, _cwd: Option<CwdCause>) {}

    /// Tells the owner of `change` how it ended.
    fn cwd_change_ended(&mut self, change: CwdChange<Self::CwdOwner>, result: Result<(), String>) {
        let _ = report_cwd_change(self, &change, result);
    }

    /// Releases the owner of a cwd change that will not commit. Nothing is
    /// reported to the user as an error.
    fn cwd_change_withdrawn(&mut self, _change: CwdChange<Self::CwdOwner>, _reason: &str) {}

    /// A reload ended, with the previous config still there if it failed.
    fn reload_ended(&mut self) {}

    /// Whether this part tells the user that a reload worked.
    fn announces_reload(&self, _scope: ReloadScope) -> bool {
        true
    }

    /// Whether the part watches its config for edits.
    fn watches_config(&self) -> bool {
        true
    }

    /// The handlers of the `ready` event run next.
    fn before_ready(&mut self) {}

    fn request_transition(&mut self, transition: LuaTransition<Self::CwdOwner>) {
        if let Some(displaced) = self.lifecycle_mut().request(transition) {
            self.cwd_change_withdrawn(displaced, "a later cwd change replaced it");
        }
    }

    /// Returns whether no reload was pending.
    fn request_reload_of(&mut self, reload: LuaTransition<Self::CwdOwner>) -> bool {
        let pending = self.lifecycle().transition();
        let new = pending.is_none_or(|transition| transition.reload.is_none());
        self.request_transition(reload);
        new
    }

    /// Requests a Lua-config-only reload for auto-reload. A pending full
    /// reload stays full.
    fn schedule_config_reload(&mut self) -> bool {
        self.request_reload_of(LuaTransition::reload(ReloadScope::Config))
    }

    /// Withdraws the pending cwd change, keeping a reload merged into it, and
    /// releases whoever waits for it.
    fn withdraw_cwd_change(&mut self, reason: &str) {
        if let Some(change) = self.lifecycle_mut().take_cwd_change() {
            self.cwd_change_withdrawn(change, reason);
        }
    }

    /// Where the part works, also after its directory was renamed.
    fn current_cwd(&self) -> PathBuf {
        let renamed = self.lifecycle().workspace.renamed_process_cwd();
        renamed.unwrap_or_else(|| self.parts().0.env.cwd())
    }

    /// The directory that `path` names from here.
    fn resolve_cwd(&self, path: PathBuf) -> Result<PathBuf, String> {
        let home = self.parts().0.env.home();
        let path = smelt_paths::path::resolve_from(path, self.current_cwd(), home);
        let path = std::fs::canonicalize(&path)
            .map_err(|error| format!("resolve cwd {}: {error}", path.display()))?;
        if !path.is_dir() {
            return Err(format!("cwd is not a directory: {}", path.display()));
        }
        Ok(path)
    }

    /// Reads the project of `cwd` off this thread, and then wakes the part.
    fn prepare_project(&self, cwd: PathBuf) -> Result<ProjectPreparation, String> {
        let root = worktree_root(self);
        workspace::prepare(self.parts().1.wakeup_sender(), move || {
            PreparedProject::load(cwd, root)
        })
    }

    /// Advances what is pending: a changed declaration, and the transition
    /// once it is at its safe point. Returns whether something happened.
    fn poll_lifecycle(&mut self) -> bool {
        let reconcile = std::mem::take(&mut self.lifecycle_mut().reconcile);
        if reconcile {
            if let Err(error) = self.reconcile_config() {
                self.notify_workspace_error_sticky(error);
            }
        }
        poll_transition(self) || reconcile
    }

    /// Watches the config that is loaded now, if the user wants that.
    fn sync_auto_reload(&mut self) {
        let (core, lua) = self.parts();
        let enabled = core.config.settings.auto_reload && self.watches_config();
        let manifest = &lua.manifest;
        let paths =
            WatchPaths::from_manifest(manifest.roots.clone(), manifest.target_cwd.as_deref());
        self.lifecycle_mut().auto_reload.set_desired(enabled, paths);
    }

    /// Starts watching the config, once the part has nothing more urgent.
    fn start_auto_reload(&mut self) {
        let files = self.parts().1.manifest.files.clone();
        self.lifecycle_mut().auto_reload.start(&files);
    }

    /// Loads and commits the first generation, which replaces the early-phase
    /// VM. When the config fails to load or activate, a generation with only
    /// the bundled runtime commits instead. When its declarations fail to
    /// resolve, it commits with the startup runtime. Either failure is
    /// recorded like a failed reload. The caller fires `ready`, with
    /// [`Self::fire_ready`], once the state it may ask for is in place.
    fn launch_lua(&mut self) -> Option<LuaBringUpError> {
        let plan = BringUp::launch(self.parts().0.env.cwd());
        let inputs = launch_inputs(self);
        let failure = match bring_up(self, &plan, LoadSource::Config, inputs) {
            Ok(unresolved) => unresolved,
            // Without a user, nothing runs that the config does not allow.
            Err(error) if !self.parts().0.frontend.is_interactive() => Some(error),
            Err(error) => {
                let inputs = launch_inputs(self);
                let bundled = bring_up(self, &plan, LoadSource::Bundled, inputs);
                if let Err(error) | Ok(Some(error)) = bundled {
                    protocol::log::entry(
                        protocol::log::Level::Error,
                        "lua_bundled_launch_failed",
                        &serde_json::json!({ "error": error.message }),
                    );
                }
                Some(error)
            }
        };
        record_outcome(self, &plan, failure.as_ref());
        failure
    }

    /// Settings from the user's own config, loaded as a launch loads it. The
    /// generation is dropped before it goes live, so none of its effects
    /// happen. Fails with the config's first load error.
    fn load_user_settings(&mut self) -> Result<smelt_core::config::ResolvedSettings, String> {
        let inputs = launch_inputs(self);
        load_candidate(self, &inputs, LoadSource::UserConfig, None)
            .map(|(generation, _)| generation.desired().config.settings.clone())
            .map_err(|failed| failed.message)
    }

    /// Fires the committed generation's `ready` event.
    fn fire_ready(&mut self, kind: BringUpKind) {
        let _perf = smelt_perf::perf::begin("lua:ready");
        self.before_ready();
        for error in self.emit_generation_event("ready", generation_event(kind)) {
            self.notify_workspace_error_sticky(error);
        }
    }

    /// Reads the declarations of the running config again, after a live write
    /// to them, and applies them.
    fn reconcile_config(&mut self) -> Result<(), String> {
        let desired = self.with_lua(|lua| lua.snapshot_desired_state())?;
        self.parts_mut().1.install_desired_state(desired);
        self.reconcile_runtime()
    }

    /// Resolves the committed generation's declarations again, also after a
    /// managed-model change, and applies the result.
    fn reconcile_runtime(&mut self) -> Result<(), String> {
        let (core, lua) = self.parts();
        let (next, managed_models) = resolve(self, lua.desired(), false)?;
        let mut project = core.projects.active().clone();
        project.set_worktree_root(Some(Path::new(&next.settings.worktree_root)));
        self.install_runtime(next, managed_models, project, false);
        self.sync_auto_reload();
        self.runtime_installed(false);
        self.drain_signals_pending();
        Ok(())
    }

    /// Brings up a full reload now, merged with any pending transition,
    /// without waiting for its safe point.
    #[cfg(any(test, feature = "harness"))]
    fn reload_now(&mut self) {
        self.request_transition(LuaTransition::reload(ReloadScope::Full));
        let transition = self
            .lifecycle_mut()
            .take_transition()
            .expect("pending transition");
        let plan = plan(self, &transition);
        let prepared = prepare_inputs(self, plan.target.clone(), plan.refresh_agent_inputs())
            .and_then(|preparation| {
                preparation
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .map_err(|error| format!("prepare workspace: {error}"))?
            });
        run_transition(self, transition, &plan, prepared);
    }

    #[cfg(any(test, feature = "harness"))]
    fn transition_can_run(&self) -> bool {
        let pending = self.lifecycle().transition();
        pending.is_some_and(|transition| self.is_safe_point(transition))
    }

    /// Has the pending transition wait until the returned sender lets it go
    /// on.
    #[cfg(any(test, feature = "harness"))]
    fn hold_transition(&mut self) -> std::sync::mpsc::Sender<()> {
        let transition = self.lifecycle().transition().expect("pending transition");
        let plan = plan(self, transition);
        let key = preparation_key(&plan);
        let preparation = prepare_inputs(self, key.target.clone(), key.refresh_agent_inputs)
            .expect("prepare workspace");
        let (go_on, held) = std::sync::mpsc::channel();
        let wakeup = self.parts().1.wakeup_sender();
        let preparation = workspace::prepare(wakeup, move || {
            let _ = held.recv();
            preparation.recv().map_err(|error| error.to_string())?
        })
        .expect("prepare workspace");
        let pending = self.lifecycle_mut().pending.as_mut();
        pending.expect("pending transition").preparation = Some((key, preparation));
        go_on
    }
}

/// Makes `generation` the running one, live, and retires the one it replaces
/// with everything the core holds for it.
pub fn commit_generation<P: Configured + ?Sized>(
    part: &mut P,
    generation: LuaGeneration<P::Runtime>,
) {
    let (core, lua) = part.parts_mut();
    core.signals.clear_lua_generation(lua.id());
    core.timers.clear_generation(lua.id());
    core.busy.retire_lua();
    lua.commit(generation);
    core.lua_generation = lua.id();
}

/// Replaces the config of `part` and tells what follows it.
pub fn install_config<P: Configured + ?Sized>(part: &mut P, mut next: RuntimeState) {
    let core = part.parts_mut().0;
    if next == core.config {
        return;
    }
    next.revision = core.config.revision.wrapping_add(1);
    let old = std::mem::replace(&mut core.config, next);
    apply_settings(part, &old.settings);
}

/// Brings everything that follows the settings of `part` up to date.
pub fn apply_settings<P: Configured + ?Sized>(
    part: &mut P,
    old: &smelt_core::config::ResolvedSettings,
) {
    part.settings_changed(old);
    let core = part.parts_mut().0;
    let settings = core.config.settings.clone();
    for decl in smelt_core::config::SETTINGS {
        core.signals
            .publish_if_changed(decl.signal, (decl.read)(&settings));
    }
    if settings.auto_reload != old.auto_reload {
        part.sync_auto_reload();
    }
}

/// Tells the user how a cwd change that nobody else waits for ended, and
/// returns what a tool may say about it.
pub fn report_cwd_change<P: Configured + ?Sized>(
    part: &mut P,
    change: &CwdChange<P::CwdOwner>,
    result: Result<(), String>,
) -> Result<(), String> {
    let operation = NotificationOperation::CwdChange;
    let Err(error) = result else {
        part.dismiss_operation_notification(operation);
        return Ok(());
    };
    let message = match change.cause {
        CwdCause::Move | CwdCause::Rename => format!("cwd change: {error}"),
        CwdCause::Restore => format!(
            "session cwd unavailable: {}: {error}; using {}",
            change.target.display(),
            part.lifecycle().workspace.cwd()
        ),
    };
    part.notify_operation_error_sticky(operation, message.clone());
    Err(message)
}

fn generation_event(kind: BringUpKind) -> GenerationEvent {
    GenerationEvent {
        kind: kind.name(),
        reason: None,
    }
}

fn worktree_root<P: Part + ?Sized>(part: &P) -> PathBuf {
    PathBuf::from(&part.parts().0.config.settings.worktree_root)
}

fn prepare_inputs<P: Configured + ?Sized>(
    part: &P,
    target: PathBuf,
    refresh_agent_inputs: bool,
) -> Result<LuaPreparation, String> {
    let prompt_inputs = part.prompt_inputs().cloned();
    let root = worktree_root(part);
    workspace::prepare(part.parts().1.wakeup_sender(), move || {
        let project = PreparedProject::load(target, root)?;
        Ok(project.with_lua_inputs(prompt_inputs, refresh_agent_inputs))
    })
}

/// The launch's inputs: those the process started with.
fn launch_inputs<P: Configured + ?Sized>(part: &P) -> LuaInputs {
    let core = part.parts().0;
    LuaInputs {
        cwd: core.env.cwd(),
        project: core.projects.active().clone(),
        prompt_inputs: part.prompt_inputs().cloned(),
        prompt_inputs_error: None,
    }
}

/// Decides what `transition` loads and commits. A reload loads for the current
/// cwd, and follows the directory to its new path when it was renamed; a cwd
/// change loads for its target.
fn plan<P: Configured + ?Sized>(part: &P, transition: &LuaTransition<P::CwdOwner>) -> BringUp {
    let (target, cwd) = match &transition.cwd {
        Some(change) => (change.target.clone(), Some(change.cause)),
        None => {
            let current = part.current_cwd();
            let renamed = current != part.parts().0.env.cwd();
            (current, renamed.then_some(CwdCause::Rename))
        }
    };
    BringUp {
        kind: if cwd.is_some() {
            BringUpKind::Cwd
        } else {
            BringUpKind::Reload
        },
        reload: transition.reload,
        target,
        cwd,
    }
}

fn preparation_key(plan: &BringUp) -> PreparationKey {
    PreparationKey {
        target: plan.target.clone(),
        refresh_agent_inputs: plan.refresh_agent_inputs(),
    }
}

/// Advances the pending transition: at its safe point, prepares its inputs off
/// this thread, then brings the generation up once they arrive.
fn poll_transition<P: Configured + ?Sized>(part: &mut P) -> bool {
    let Some(pending) = &part.lifecycle().pending else {
        return false;
    };
    if !part.is_safe_point(&pending.transition) {
        return false;
    }
    let plan = plan(part, &pending.transition);
    let key = preparation_key(&plan);
    let prepared = match &pending.preparation {
        Some((prepared_for, receiver)) if *prepared_for == key => match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("workspace preparation worker stopped".into()),
        },
        _ => match prepare_inputs(part, key.target.clone(), key.refresh_agent_inputs) {
            Ok(receiver) => {
                if let Some(pending) = &mut part.lifecycle_mut().pending {
                    pending.preparation = Some((key, receiver));
                }
                return true;
            }
            Err(error) => Err(error),
        },
    };
    let transition = part.lifecycle_mut().take_transition();
    run_transition(
        part,
        transition.expect("pending transition"),
        &plan,
        prepared,
    );
    true
}

fn run_transition<P: Configured + ?Sized>(
    part: &mut P,
    transition: LuaTransition<P::CwdOwner>,
    plan: &BringUp,
    prepared: Result<LuaInputs, String>,
) {
    let result = if let Some(reason) = part.with_lua(|lua| lua.unsaved_reason()) {
        Err(LuaBringUpError::new("reload", None, reason))
    } else {
        prepared
            .map_err(|error| LuaBringUpError::new("prepare", None, error))
            .and_then(|prepared| bring_up(part, plan, LoadSource::Config, prepared))
            .and_then(|unresolved| {
                part.fire_ready(plan.kind);
                unresolved.map_or(Ok(()), Err)
            })
    };
    record_outcome(part, plan, result.as_ref().err());
    match transition.cwd {
        Some(change) => {
            let result = result.map_err(|error| error.to_string());
            part.cwd_change_ended(change, result);
        }
        None => part.reload_ended(),
    }
}

/// Records how bringing up a generation ended. A failure is announced once and
/// stays recorded until a generation commits. A cwd change alone reports its
/// failure to its owner instead.
fn record_outcome<P: Configured + ?Sized>(
    part: &mut P,
    plan: &BringUp,
    failure: Option<&LuaBringUpError>,
) {
    let lua = part.parts_mut().1;
    let Some(error) = failure else {
        lua.set_failure(None);
        let quiet = !lua.warnings().is_empty();
        let announces = plan
            .reload
            .is_some_and(|scope| part.announces_reload(scope));
        if announces && !quiet {
            part.notify("lua reloaded".into());
        }
        return;
    };
    let report = match (plan.kind, plan.reload) {
        (BringUpKind::Launch, _) => "launch",
        (_, Some(_)) => "reload",
        (_, None) => return,
    };
    let message = format!("lua {report}: {error}");
    let known = lua.failure().map(|failure| &failure.message) == Some(&message);
    lua.set_failure(Some(LuaBringUpError {
        message: message.clone(),
        location: error.location.clone(),
    }));
    if !known {
        part.notify_workspace_error_sticky(message);
    }
}

/// Loads a candidate generation and, once it validated, commits it.
///
/// The candidate runs on a fresh VM. A load, resolution, cwd or watcher
/// failure leaves the committed generation, its resources and every effect
/// untouched, except that the retiring generation has already run its queued
/// work and flushed its persistent state: both are safe to have happened early.
/// Once the candidate validated, the retiring generation fires its `unload`
/// event against its own state; then it retires, the candidate goes live with
/// what it staged, and effects run in a fixed order. The caller fires `ready`
/// after that.
///
/// Returns `Ok(Some(error))` when the generation committed but its declarations
/// failed to resolve, which only happens without a running generation to keep:
/// the startup runtime stays.
fn bring_up<P: Configured + ?Sized>(
    part: &mut P,
    plan: &BringUp,
    source: LoadSource,
    prepared: LuaInputs,
) -> Result<Option<LuaBringUpError>, LuaBringUpError> {
    if plan.replaces_running() {
        settle(part, plan.kind);
    }
    let state = plan.replaces_running().then(|| {
        let carried = part.parts().1.base().carried_state();
        carried.map_err(|error| error.to_string())
    });
    let (generation, staged) = load_candidate(part, &prepared, source, state)?;
    let candidate_id = generation.id();
    // Reported once the candidate shows.
    let mut errors = Vec::new();
    let mut unresolved = None;
    let resolved = resolve_candidate(part, generation.desired(), plan);
    let (runtime, managed_models) = match resolved {
        Ok((resolved, ignored)) => {
            errors.extend(ignored);
            resolved
        }
        Err(error) if !plan.replaces_running() => {
            unresolved = Some(error);
            (part.parts().0.config.clone(), part.managed_models())
        }
        Err(error) => {
            discard_candidate(part, candidate_id);
            return Err(error);
        }
    };
    let staged_cwd = match plan.cwd {
        Some(_) => Some(StagedCwd::stage(prepared.cwd.clone()).map_err(|error| {
            discard_candidate(part, candidate_id);
            LuaBringUpError::new("cwd", Some(prepared.cwd.clone()), error)
        })?),
        None => None,
    };
    generation.base().start_watchers().map_err(|error| {
        discard_candidate(part, candidate_id);
        let error = format!("activate Lua candidate: {error}");
        LuaBringUpError::new("activation", None, error)
    })?;

    // The candidate validated: the running generation ends.
    if plan.replaces_running() {
        errors.extend(part.emit_generation_event("unload", generation_event(plan.kind)));
    }
    part.commit(generation, staged);
    if plan.replaces_running() {
        part.invalidate_notices(NoticeInvalidation::Workspace);
    }
    for error in errors {
        part.notify_workspace_error_sticky(error);
    }
    let shared = std::sync::Arc::clone(part.parts().1.base().shared());
    for notice in shared.take_staged_notices() {
        part.record_notice(notice.kind, notice.source, notice.body);
    }
    shared.commit_staged_logs();
    for warning in part.parts().1.warnings().to_vec() {
        part.notify_warn(warning);
    }

    let mut project = prepared.project;
    project.set_worktree_root(Some(Path::new(&runtime.settings.worktree_root)));
    part.install_runtime(runtime, managed_models, project, !plan.replaces_running());
    let refreshed = prepared
        .prompt_inputs
        .filter(|_| plan.refresh_agent_inputs());
    if let Some(error) = prepared.prompt_inputs_error {
        part.notify_workspace_error_sticky(error);
    }
    if let Some((staged, cause)) = staged_cwd.zip(plan.cwd) {
        let cwd = staged.commit();
        part.parts_mut().0.env.set_cwd(cwd.clone());
        part.lifecycle_mut().workspace.install_cwd(cwd);
        part.cwd_changed(cause);
    }
    part.sync_auto_reload();
    part.runtime_installed(plan.reload == Some(ReloadScope::Full));
    if let Some(inputs) = refreshed {
        part.prompt_inputs_changed(inputs, plan.cwd);
    }
    Ok(unresolved)
}

/// Lets the retiring generation finish what it owns before a candidate loads:
/// its queued callbacks, commands and close handlers run. Budgeted pumps leave
/// the rest queued, so a callback that keeps queuing more cannot hold the
/// transition.
fn settle<P: Configured + ?Sized>(part: &mut P, kind: BringUpKind) {
    part.before_retiring(kind);
    for _ in 0..SETTLE_PUMPS {
        if !part.has_queued_lua_work() {
            break;
        }
        part.pump_lua();
    }
}

type Loaded<P> = (
    LuaGeneration<<P as Part>::Runtime>,
    <P as Configured>::Staged,
);

fn load_candidate<P: Configured + ?Sized>(
    part: &mut P,
    inputs: &LuaInputs,
    source: LoadSource,
    state: Option<Result<smelt_core::lua::carried_state::CarriedState, String>>,
) -> Result<Loaded<P>, LuaBringUpError> {
    let inputs = CandidateInputs {
        target_cwd: &inputs.cwd,
        skills: inputs
            .prompt_inputs
            .as_ref()
            .map(|inputs| Arc::clone(&inputs.skills)),
        source,
    };
    let candidate = part.parts().1.next_candidate(inputs, state);
    let candidate_id = candidate.id();
    let (loaded, staged) = part.load(candidate);
    match loaded {
        Ok(generation) => Ok((generation, staged)),
        Err(error) => {
            discard_candidate(part, candidate_id);
            Err(error)
        }
    }
}

fn discard_candidate<P: Part + ?Sized>(part: &mut P, generation: u64) {
    let core = part.parts_mut().0;
    core.signals.clear_lua_generation(generation);
    core.timers.clear_generation(generation);
}

/// The runtime config and managed model catalog that declarations resolve to.
type Resolved = (RuntimeState, ManagedModels);

/// Resolves a candidate's declarations into a runtime. Command-line overrides
/// the loaded config cannot satisfy are dropped for the rest of the process
/// rather than failing the config; the returned message says so.
fn resolve_candidate<P: Configured + ?Sized>(
    part: &mut P,
    desired: &LuaDesiredState,
    plan: &BringUp,
) -> Result<(Resolved, Option<String>), LuaBringUpError> {
    let launch = !plan.replaces_running();
    let error = match resolve(part, desired, launch) {
        Ok(resolved) => return Ok((resolved, None)),
        Err(error) => error,
    };
    let overrides = &mut part.parts_mut().0.startup_overrides;
    let config_only = smelt_core::StartupOverrides {
        request_audit_env: overrides.request_audit_env,
        ..Default::default()
    };
    if *overrides != config_only {
        let dropped = std::mem::replace(overrides, config_only);
        if let Ok(resolved) = resolve(part, desired, launch) {
            let ignored = format!("command-line options ignored: {error}");
            part.lifecycle_mut().ignored_options = Some(error);
            return Ok((resolved, Some(ignored)));
        }
        part.parts_mut().0.startup_overrides = dropped;
    }
    Err(LuaBringUpError::new("runtime_resolution", None, error))
}

/// Resolves `desired` into a runtime. At launch the startup selections apply;
/// later resolutions keep the current runtime's choices.
fn resolve<P: Configured + ?Sized>(
    part: &P,
    desired: &LuaDesiredState,
    launch: bool,
) -> Result<Resolved, String> {
    let core = part.parts().0;
    let kept = RuntimeSelections::default();
    let (selections, previous) = if launch {
        (&part.lifecycle().startup_selections, None)
    } else {
        (&kept, Some(&core.config))
    };
    let mut config = desired.config.clone();
    let mut managed_models = part.managed_models();
    managed_models.inject_providers(&mut config);
    managed_models.sync_desired(&config, core.config.revision.wrapping_add(1));
    let mut available_models = config.resolve_models();
    managed_models.inject(&config, &mut available_models);
    let mut runtime = smelt_core::resolve_runtime(RuntimeInputs {
        config: &config,
        startup: &core.startup_overrides,
        available_models: &available_models,
        registered_modes: &desired.modes,
        selections,
        previous,
    })
    .map_err(|error| format!("runtime config reconciliation failed: {error}"))?;
    managed_models.mark_missing_credentials(&mut runtime);
    Ok((runtime, managed_models))
}
