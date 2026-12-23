//! smelt fuzz targets.
//!
//! Every target is one module under [`targets`] exposing a serde-serializable
//! `Input` and a `run(input)` function. The libFuzzer entry points in
//! `fuzz_targets/` decode `Input` from raw bytes with `arbitrary`; regression
//! seeds, replay and shrinking use its JSON form through [`TARGETS`].

pub mod app;
pub mod arb;
pub mod capture;
pub mod explore;
pub mod history;
pub mod runtime;
pub mod shrink;
pub mod swarm;
pub mod targets;
pub mod text_model;
mod trace;
pub mod vt;

#[cfg(test)]
mod regression;

use arbitrary::{Arbitrary, Unstructured};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

/// One registered fuzz target, usable on raw libFuzzer bytes or JSON.
pub struct Target {
    pub name: &'static str,
    /// Decode raw libFuzzer bytes exactly as `fuzz_target!` does and return
    /// the input's JSON form.
    pub decode: fn(&[u8]) -> Result<Value, String>,
    /// Deserialize a JSON input and run it. `Err` means the JSON does not
    /// describe this target's input; failures inside the run panic.
    pub run_json: fn(Value) -> Result<(), String>,
}

/// Result of replaying one JSON input in-process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replay {
    Passed,
    /// The run panicked; see [`capture::run`] for the fingerprint format.
    Failed(String),
    /// The JSON does not describe this target's input.
    Invalid(String),
}

impl Target {
    /// Run `value` under [`capture::run`], so panics from any thread fail it.
    pub fn replay(&self, value: Value) -> Replay {
        match capture::run(|| (self.run_json)(value)) {
            Ok(Ok(())) => Replay::Passed,
            Ok(Err(error)) => Replay::Invalid(error),
            Err(fingerprint) => Replay::Failed(fingerprint),
        }
    }
}

/// Look up a registered target by name.
pub fn target(name: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|target| target.name == name)
}

fn decode<I: for<'a> Arbitrary<'a> + Serialize>(bytes: &[u8]) -> Result<Value, String> {
    let minimum = I::size_hint(0).0;
    if bytes.len() < minimum {
        return Err(format!("libFuzzer requires at least {minimum} bytes"));
    }
    let input = I::arbitrary_take_rest(Unstructured::new(bytes)).map_err(|e| e.to_string())?;
    serde_json::to_value(&input).map_err(|e| e.to_string())
}

fn run_json<I: DeserializeOwned, R>(value: Value, run: fn(I) -> R) -> Result<R, String> {
    let input = serde_json::from_value(value).map_err(|e| e.to_string())?;
    Ok(run(input))
}

macro_rules! targets {
    ($($name:ident),* $(,)?) => {
        /// Every fuzz target. The tests check this list against the
        /// `fuzz_targets/` entry points and the seed directories.
        pub const TARGETS: &[Target] = &[$(Target {
            name: stringify!($name),
            decode: decode::<targets::$name::Input>,
            run_json: |value| run_json(value, targets::$name::run),
        }),*];

        /// Re-encode a JSON input through its typed form and JSON text, the
        /// path every committed seed takes.
        #[cfg(test)]
        const JSON_ROUND_TRIPS: &[(&str, fn(&Value) -> Result<Value, String>)] = &[$((
            stringify!($name),
            |value| {
                let input: targets::$name::Input =
                    serde_json::from_str(&value.to_string()).map_err(|e| e.to_string())?;
                serde_json::to_value(&input).map_err(|e| e.to_string())
            },
        )),*];
    };
}

targets! {
    ansi_parser,
    attached_ops,
    claude_code,
    edit_ops,
    engine_events,
    engine_turns,
    grid_invariants,
    html,
    lua_loop,
    mermaid,
    notebook,
    parsers,
    path_rules,
    provider_body,
    provider_stream,
    smelt_loop,
    store_state,
    term_input,
    text_ops,
    transcript_ops,
    transcript_render,
}

/// Tests that run target code hold this guard, because fuzz executions are
/// single-threaded but the test harness is not: `TestApp` reloads
/// process-wide Lua settings, and the replay panic hook attributes a panic
/// on any thread to the run in progress.
#[cfg(test)]
pub(crate) fn serial_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static GLOBAL_STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GLOBAL_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
