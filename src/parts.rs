//! Running the part of smelt that this process is: a session, or the UI in a
//! terminal.

use serde::Serialize;
use smelt_core::env::RuntimeEnv;
use smelt_core::lua::LuaRuntime;
use smelt_core::prompt_inputs::PromptInputs;
use smelt_core::{RuntimeSelections, RuntimeState, StartupOverrides};
use smelt_harness::lifecycle::exit::{save_handoff, take_handoff, ExitStatus, NextProcess};
use smelt_harness::lifecycle::signals;
use smelt_harness::session::{self, Session, SessionOptions};
use smelt_harness::startup::Services;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tui::app::{AppEvent, TuiApp, TuiAppOptions, Viewer};

/// What both parts start with.
pub struct Setup {
    pub runtime: RuntimeState,
    pub overrides: StartupOverrides,
    pub selections: RuntimeSelections,
    pub lua: LuaRuntime,
    pub env: Arc<RuntimeEnv>,
    /// Holds what the previous process of this part left.
    pub handoff: Option<PathBuf>,
}

/// What a session starts with besides.
pub struct Agent {
    pub services: Services,
    pub prompt_inputs: PromptInputs,
    pub managed_models: smelt_harness::managed_models::ManagedModels,
    pub persistence: smelt_session::SessionPersistence,
    pub origin: smelt_session::SessionOrigin,
}

/// How a part ended.
pub struct Ended {
    pub status: ExitStatus,
    /// The process that goes on from this one.
    pub next: Option<Next>,
}

pub struct Next {
    pub argv: Vec<String>,
    pub handoff: Option<PathBuf>,
    pub selections: Option<RuntimeState>,
    pub same_session: bool,
}

impl Next {
    fn of(process: NextProcess<impl Serialize>, env: &RuntimeEnv) -> Self {
        let handoff = save_handoff(process.handoff, env.runtime_dir())
            .inspect_err(|error| eprintln!("smelt: write handoff: {error}"));
        Self {
            argv: process.argv,
            handoff: handoff.ok(),
            selections: process.selections.cloned(),
            same_session: process.same_session,
        }
    }
}

fn read_handoff<H: serde::de::DeserializeOwned>(path: Option<&Path>) -> Option<H> {
    take_handoff(path?)
        .inspect_err(|error| eprintln!("smelt: read handoff: {error}"))
        .ok()
}

/// Runs the session until it ends.
pub async fn run_session(
    setup: Setup,
    agent: Agent,
    launch: impl FnOnce(Option<session::handoff::Handoff>) -> session::RunOptions,
) -> Ended {
    let (events, received) = mpsc::unbounded_channel();
    let signalled = events.clone();
    let end = move |_| {
        let _ = signalled.send(session::Event::Terminate);
        true
    };
    signals::watch(end, || {}).expect("install signal handlers");
    let handoff = read_handoff(setup.handoff.as_deref());
    let mut session = Session::new(
        setup.runtime,
        setup.overrides,
        agent.services.engine,
        setup.lua,
        Arc::new(protocol::clock::RealClock),
        Arc::clone(&setup.env),
        SessionOptions {
            events: Some((events, received)),
            managed_models: Some(agent.managed_models),
            mcp: Some(agent.services.mcp),
            prompt_inputs: Some(agent.prompt_inputs),
            startup_selections: setup.selections,
            persistence: agent.persistence,
            origin: agent.origin,
        },
    );
    session.run(launch(handoff)).await;
    for error in session.shutdown_lua() {
        eprintln!("smelt: {error}");
    }
    Ended {
        status: session.exit_status().cloned().unwrap_or_default(),
        next: session.restart().map(|next| Next::of(next, &setup.env)),
    }
}

/// Runs the UI in the terminal of this process until its user leaves.
pub async fn run_ui(
    setup: Setup,
    viewer: Option<Viewer>,
    launch: impl FnOnce(Option<tui::app::handoff::Handoff>) -> tui::app::RunOptions,
) -> Ended {
    let (events, received) = mpsc::unbounded_channel::<AppEvent>();
    tui::signals::watch(events.clone()).expect("install signal handlers");
    let construct = smelt_perf::perf::begin("startup:tui_construct");
    let handoff = read_handoff(setup.handoff.as_deref());
    let mut app = TuiApp::new(
        setup.runtime,
        setup.overrides,
        tui::lua::LuaRuntime::from_core(setup.lua),
        Arc::new(protocol::clock::RealClock),
        Arc::clone(&setup.env),
        TuiAppOptions {
            events: Some((events, received)),
            startup_selections: setup.selections,
            viewer,
        },
    );
    drop(construct);
    app.run(launch(handoff)).await;
    // The terminal is back in its normal state, so the `unload` handlers can
    // print to it, as the hint how to resume does.
    for error in app.shutdown_lua() {
        eprintln!("smelt: {error}");
    }
    Ended {
        status: app.exit_status().cloned().unwrap_or_default(),
        next: app.restart().map(|next| Next::of(next, &setup.env)),
    }
}
