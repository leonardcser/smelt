//! Lua generations: each config load runs on a fresh VM, and replaces the
//! running one only once it loaded without an error.

use super::runtime::LuaExecution;
use super::{GenerationLoad, LoadSource, LuaLoadFailureLocation, LuaRuntime, LuaShared, Wakeup};
use crate::trust::TrustState;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

/// The runtime a part of smelt, its session or its UI, runs its config on:
/// [`LuaRuntime`] with the API of that part.
pub trait PartRuntime: Sized {
    fn base(&self) -> &LuaRuntime;
    fn base_mut(&mut self) -> &mut LuaRuntime;

    /// A fresh VM for the next generation: empty registries over the services
    /// of the same session.
    fn next_generation(&self, target_cwd: Option<&Path>) -> Self;

    /// What the config that loaded declares and this part cannot use.
    fn config_warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Empties the registries of a generation that has been replaced.
    fn retire(&self) {
        self.base().retire();
    }
}

/// The runtime of a part that adds nothing to it but functions.
impl PartRuntime for LuaRuntime {
    fn base(&self) -> &LuaRuntime {
        self
    }

    fn base_mut(&mut self) -> &mut LuaRuntime {
        self
    }

    fn next_generation(&self, target_cwd: Option<&Path>) -> Self {
        LuaRuntime::next_generation(self, target_cwd)
    }
}

/// What one generation loaded its config from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LuaLoadManifest {
    pub roots: Vec<PathBuf>,
    pub files: crate::fs_watch::FileHashes,
    pub target_cwd: Option<PathBuf>,
}

impl LuaLoadManifest {
    fn discover(runtime: &LuaRuntime, target_cwd: Option<&Path>) -> Self {
        Self {
            roots: runtime.load_manifest_roots(target_cwd),
            files: runtime.loaded_config_files(),
            target_cwd: target_cwd.map(Path::to_path_buf),
        }
    }
}

/// What the config declares.
#[derive(Clone)]
pub struct LuaDesiredState {
    pub config: crate::config::Config,
    pub modes: Vec<protocol::AgentMode>,
}

impl LuaDesiredState {
    fn collect(runtime: &LuaRuntime) -> Self {
        Self {
            config: runtime.to_config(),
            modes: runtime.mode_names(),
        }
    }
}

impl LuaExecution {
    /// The declarations of the running config, unless it failed to load.
    pub fn snapshot_desired_state(&self) -> Result<LuaDesiredState, String> {
        match self.load_error() {
            Some(error) => Err(error.to_string()),
            None => Ok(LuaDesiredState::collect(self)),
        }
    }
}

/// Why a generation did not come up.
#[derive(Clone, Debug)]
pub struct LuaBringUpError {
    pub message: String,
    pub location: LuaLoadFailureLocation,
}

impl LuaBringUpError {
    pub fn new(phase: &'static str, path: Option<PathBuf>, message: String) -> Self {
        Self {
            message,
            location: LuaLoadFailureLocation { phase, path },
        }
    }
}

impl std::fmt::Display for LuaBringUpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Why a generation comes up: the `kind` of its `ready` event and of the
/// `unload` event of the generation it replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BringUpKind {
    Launch,
    Reload,
    Cwd,
}

impl BringUpKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Reload => "reload",
            Self::Cwd => "cwd",
        }
    }
}

/// Inputs every candidate shares, whatever generation it replaces.
pub struct CandidateInputs<'a> {
    pub target_cwd: &'a Path,
    /// What `smelt.skills` finds while the config loads. Without them it reads
    /// the disk.
    pub skills: Option<Arc<crate::skills::SkillLoader>>,
    pub source: LoadSource,
}

type CarriedState = Result<super::carried_state::CarriedState, String>;

/// A generation that has not loaded yet.
///
/// The caller runs [`Self::load`] inside one scoped Lua entry, so the config
/// can use the API without aliasing the committed [`LuaGeneration`]. Until
/// activation the candidate refuses live-only APIs, and external effects stay
/// staged.
pub struct LuaCandidate<R> {
    runtime: R,
    state: Option<CarriedState>,
    target_cwd: PathBuf,
    source: LoadSource,
}

impl<R: PartRuntime> LuaCandidate<R> {
    pub fn id(&self) -> u64 {
        self.runtime.base().shared().generation_id()
    }

    pub fn runtime(&self) -> &R {
        &self.runtime
    }

    pub fn load(mut self) -> Result<LuaGeneration<R>, LuaBringUpError> {
        let load = GenerationLoad {
            cwd: Some(&self.target_cwd),
            state: self
                .state
                .as_ref()
                .map(|state| state.as_ref().map_err(String::as_str)),
            source: self.source,
        };
        if let Some(message) = self.runtime.base_mut().load_generation(load) {
            let location = self.runtime.base().load_failure_location().cloned();
            return Err(LuaBringUpError {
                message,
                location: location.unwrap_or(LuaLoadFailureLocation {
                    phase: "load",
                    path: None,
                }),
            });
        }
        let desired = self
            .runtime
            .base()
            .execution()
            .snapshot_desired_state()
            .map_err(|message| LuaBringUpError::new("runtime_resolution", None, message))?;
        let mut warnings = self.runtime.base_mut().take_load_warnings();
        warnings.extend(self.runtime.config_warnings());
        Ok(LuaGeneration {
            desired,
            manifest: LuaLoadManifest::discover(self.runtime.base(), Some(&self.target_cwd)),
            project_trust: self.runtime.base().project_trust_state(&self.target_cwd),
            warnings,
            runtime: self.runtime,
        })
    }
}

pub struct LuaGeneration<R> {
    runtime: R,
    desired: LuaDesiredState,
    pub manifest: LuaLoadManifest,
    pub project_trust: TrustState,
    warnings: Vec<String>,
}

impl<R: PartRuntime> LuaGeneration<R> {
    /// The generation a part holds until its first one commits: the VM that
    /// ran the early phase before argv was parsed, with nothing else loaded.
    /// It retires like any other.
    pub fn early(runtime: R, target_cwd: Option<&Path>) -> Self {
        Self {
            desired: LuaDesiredState::collect(runtime.base()),
            manifest: LuaLoadManifest::discover(runtime.base(), target_cwd),
            project_trust: TrustState::NoContent,
            warnings: Vec::new(),
            runtime,
        }
    }

    pub fn id(&self) -> u64 {
        self.runtime.base().shared().generation_id()
    }

    pub fn desired(&self) -> &LuaDesiredState {
        &self.desired
    }

    /// Install declarations reconstructed from the committed VM after a live
    /// write to them. The caller evaluates the VM through a detached execution
    /// handle while its host is scoped.
    pub fn install_desired_state(&mut self, desired: LuaDesiredState) {
        self.desired = desired;
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

impl<R> std::ops::Deref for LuaGeneration<R> {
    type Target = R;

    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

impl<R> std::ops::DerefMut for LuaGeneration<R> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.runtime
    }
}

/// The committed generation of a part, and what wakes its event loop.
pub struct LuaController<R> {
    generation: LuaGeneration<R>,
    wakeup_tx: mpsc::UnboundedSender<Wakeup>,
    wakeup_rx: mpsc::UnboundedReceiver<Wakeup>,
    failure: Option<LuaBringUpError>,
}

impl<R: PartRuntime> LuaController<R> {
    pub fn new(generation: LuaGeneration<R>) -> Self {
        let (wakeup_tx, wakeup_rx) = mpsc::unbounded_channel();
        generation
            .base()
            .shared()
            .waker()
            .install(wakeup_tx.clone());
        Self {
            generation,
            wakeup_tx,
            wakeup_rx,
            failure: None,
        }
    }

    pub fn wakeup_sender(&self) -> mpsc::UnboundedSender<Wakeup> {
        self.wakeup_tx.clone()
    }

    pub async fn receive_wakeup(&mut self) -> Option<()> {
        let wakeup = self.wakeup_rx.recv().await?;
        self.note_wakeup(wakeup);
        Some(())
    }

    fn note_wakeup(&self, wakeup: Wakeup) {
        if wakeup == Wakeup::Paint {
            self.generation.base().shared().request_frame();
        }
    }

    /// Consume every pending wakeup; returns whether there was one.
    pub fn take_wakeups(&mut self) -> bool {
        let mut woken = false;
        while let Ok(wakeup) = self.wakeup_rx.try_recv() {
            self.note_wakeup(wakeup);
            woken = true;
        }
        woken
    }

    /// The next generation's candidate, on a fresh VM that runs its early
    /// files itself. `state` seeds its `smelt.state` from this generation's
    /// snapshot, or names why the snapshot failed.
    pub fn next_candidate(
        &self,
        inputs: CandidateInputs<'_>,
        state: Option<CarriedState>,
    ) -> LuaCandidate<R> {
        let id = self.generation.id().wrapping_add(1);
        let runtime = self.generation.next_generation(Some(inputs.target_cwd));
        let shared: &Arc<LuaShared> = runtime.base().shared();
        shared.set_candidate_skills(inputs.skills);
        shared.set_generation_id(id);
        runtime.base().set_wakeup_sender(self.wakeup_sender());
        LuaCandidate {
            runtime,
            state,
            target_cwd: inputs.target_cwd.to_path_buf(),
            source: inputs.source,
        }
    }

    /// Make `generation` the committed one, live, and retire the one it
    /// replaces.
    pub fn commit(&mut self, generation: LuaGeneration<R>) {
        std::mem::replace(&mut self.generation, generation).retire();
        self.generation.base().activate();
    }

    /// The failure of the last bring-up, until a generation commits.
    pub fn failure(&self) -> Option<&LuaBringUpError> {
        self.failure.as_ref()
    }

    pub fn set_failure(&mut self, failure: Option<LuaBringUpError>) {
        self.failure = failure;
    }
}

impl<R> std::ops::Deref for LuaController<R> {
    type Target = LuaGeneration<R>;

    fn deref(&self) -> &Self::Target {
        &self.generation
    }
}

impl<R> std::ops::DerefMut for LuaController<R> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paint_wakeup_asks_for_a_frame_and_work_does_not() {
        let generation = LuaGeneration::early(LuaRuntime::new(), None);
        let mut controller = LuaController::new(generation);

        controller.shared().take_frame_request();
        controller.wakeup_sender().send(Wakeup::Work).unwrap();
        assert!(controller.take_wakeups());
        assert!(!controller.take_wakeups());
        assert!(!controller.shared().take_frame_request());

        controller.shared().waker().as_wake().wake();
        assert!(controller.take_wakeups());
        assert!(controller.shared().take_frame_request());
    }
}
