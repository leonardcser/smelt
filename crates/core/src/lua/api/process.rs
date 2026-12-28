//! `smelt.process` - process helpers backed by the shell job supervisor.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::child_process::ChildEvent;
use crate::child_process::ChildProcess;
use crate::lua::children::ChildEntry;
use crate::lua::doc::{Home, Tier};
use crate::lua::event_stream::{EventStream, StreamReader};
use crate::lua::lua_type::LuaCallback;
use crate::lua::module::LuaMod;
use crate::lua::shared::lock;
use crate::lua::{LuaJson, LuaShared};
use smelt_tools::process;
use smelt_tools::workspace::{ProcessKind, ProcessSpec};

/// Options accepted by `smelt.process.list`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.process.ListOpts")]
pub struct LuaListOpts {
    /// Include stopping jobs and retained background results, newest results first.
    pub finished: Option<bool>,
}

/// Options of `smelt.process.spawn_bg`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.process.SpawnBgOpts")]
struct SpawnBgOpts {
    /// What the command does, in a few words. Names the job in lists and notices; defaults to the start of the command.
    description: Option<String>,
    /// Keep the session waiting for the job and start a turn when it exits. Defaults to true; set false for detached services.
    notify_on_completion: Option<bool>,
    /// Inside a tool call the job runs in the call's sandbox; false runs it unconfined.
    sandbox: Option<bool>,
}

/// Options of `smelt.process.run`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.process.RunOpts")]
struct RunOpts {
    /// Working directory, relative to the runtime cwd. Defaults to it.
    cwd: Option<String>,
    /// Extra environment variables.
    #[lua(default)]
    env: HashMap<String, String>,
    /// Kill the child after this many milliseconds and set `timed_out`.
    timeout_ms: Option<u64>,
    /// Text for the child's stdin.
    stdin: Option<String>,
    /// Most bytes kept of each output stream. Defaults to 100 KB; at most 32 MB.
    max_output_bytes: Option<usize>,
    /// Inside a tool call the child runs in the call's sandbox; false runs it unconfined.
    sandbox: Option<bool>,
}

impl RunOpts {
    fn into_process(
        self,
        runtime_cwd: &Path,
        sandbox: Option<smelt_sandbox::Policy>,
    ) -> LuaResult<process::Options> {
        if self
            .max_output_bytes
            .is_some_and(|limit| limit == 0 || limit > process::MAX_OUTPUT_BYTES)
        {
            return Err(mlua::Error::external(format!(
                "max_output_bytes must be between 1 and {}",
                process::MAX_OUTPUT_BYTES
            )));
        }
        Ok(process::Options {
            cwd: child_cwd(self.cwd, runtime_cwd),
            env: self.env,
            timeout: self.timeout_ms.map(Duration::from_millis),
            stdin: self.stdin,
            max_output_bytes: self.max_output_bytes,
            sandbox,
        })
    }
}

/// How a child ended.
#[allow(dead_code)]
#[derive(LuaOpts)]
#[lua(name = "smelt.process.Exit")]
struct ChildExit {
    /// Exit code, when the child exited.
    code: Option<i32>,
    /// Signal number, when a signal ended the child.
    signal: Option<i32>,
}

/// Options of `smelt.process.spawn`. Handlers run in one task, in the order the events happen; a handler that yields delays the next events.
#[allow(dead_code)] // The Lua wrapper calls the handlers.
#[derive(LuaOpts)]
#[lua(name = "smelt.process.SpawnOpts")]
struct SpawnOpts {
    /// Working directory, relative to the runtime cwd. Defaults to it.
    cwd: Option<String>,
    /// Extra environment variables.
    #[lua(default)]
    env: HashMap<String, String>,
    /// Inside a tool call the child runs in the call's sandbox; false runs it unconfined.
    sandbox: Option<bool>,
    /// Output bytes as they arrive, unchanged: a chunk can end inside a UTF-8 character or a message.
    on_stdout: Option<LuaCallback<(String,), ()>>,
    /// Error output, like `on_stdout`.
    on_stderr: Option<LuaCallback<(String,), ()>>,
    /// Called once, after the last output.
    on_exit: Option<LuaCallback<(ChildExit,), ()>>,
}

/// How a background job ended.
#[allow(dead_code)]
#[derive(LuaOpts)]
#[lua(name = "smelt.process.JobEnd")]
struct JobEnd {
    /// `"exited"`, `"signaled"`, `"oom"` or `"stopped"`.
    termination: String,
    /// Exit code, when it exited.
    exit_code: Option<i32>,
}

/// Options of `smelt.process.follow`. Handlers run in one task, in order; a handler that yields delays the next ones.
#[allow(dead_code)] // The Lua wrapper calls the handlers.
#[derive(LuaOpts)]
#[lua(name = "smelt.process.FollowOpts")]
struct FollowOpts {
    /// New lines of stdout and stderr. Lines that arrive close together come in one list.
    on_lines: Option<LuaCallback<(Vec<String>,), ()>>,
    /// Called once, after the last lines.
    on_exit: Option<LuaCallback<(JobEnd,), ()>>,
}

/// The least time between two lists of lines, so that a job that prints a lot
/// does not keep Lua busy.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(100);

/// Pushes what a job prints and then how it ended.
async fn forward_output(mut job: process::OutputFollower, output: EventStream<serde_json::Value>) {
    while let Some(lines) = job.next_lines().await {
        let lines = serde_json::json!({ "lines": lines });
        output.push_bounded(lines, 1).await;
        tokio::time::sleep(FOLLOW_INTERVAL).await;
    }
    if let Some((termination, exit_code)) = job.end() {
        output.push(serde_json::json!({
            "termination": termination.as_str(),
            "exit_code": exit_code,
        }));
    }
}

/// `cwd` relative to the runtime cwd, which is also the default.
fn child_cwd(cwd: Option<String>, runtime_cwd: &Path) -> PathBuf {
    cwd.map_or_else(|| runtime_cwd.to_path_buf(), |cwd| runtime_cwd.join(cwd))
}

/// The sandbox for a command: the one of the tool call that starts it (see
/// `smelt.sandbox`), unless `sandbox` is false.
fn sandbox_for(
    shared: &LuaShared,
    sandbox: Option<bool>,
) -> LuaResult<Option<smelt_sandbox::Policy>> {
    if sandbox == Some(false) {
        return Ok(None);
    }
    super::sandbox::current(shared, None)
}

pub(super) fn configured_shell() -> process::ShellSpec {
    crate::host::try_with_session_core(|core| core.shell_spec())
        .or_else(|| crate::host::try_with_core(|core| core.config.settings.shell_spec()))
        .unwrap_or_default()
}

fn current_shell_spec(
    shared: &Arc<LuaShared>,
    sandbox: Option<bool>,
) -> LuaResult<process::ShellSpec> {
    Ok(process::ShellSpec {
        sandbox: sandbox_for(shared, sandbox)?,
        ..configured_shell()
    })
}

fn process_table(lua: &Lua, id: &str, running: bool) -> LuaResult<mlua::Table> {
    let row = lua.create_table()?;
    row.set("running", running)?;
    let stopping = running
        && crate::host::try_with_session_core(|core| core.process_stopping(id)).unwrap_or(false);
    row.set("stopping", stopping)?;
    Ok(row)
}

fn output_table(lua: &Lua, id: &str, out: process::JobOutput) -> LuaResult<mlua::Table> {
    let t = process_table(lua, id, out.running)?;
    t.set("text", out.text)?;
    t.set("exit_code", out.exit_code)?;
    t.set("termination", out.termination.map(|end| end.as_str()))?;
    t.set("pid", out.pid)?;
    t.set("elapsed_ms", out.elapsed_ms)?;
    Ok(t)
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "process",
        "Run subprocesses and manage contained shell jobs. Background jobs are non-blocking; foreground jobs stream bounded output and wait for completion.",
        Tier::Host,
    )?;
    m.at(Home::State).fn_(
        "list",
        "List running jobs and native agent commands without reading output. Each row is `{ id, pid?, command, description?, cwd?, started_at_ms, elapsed_ms, running, stopping, awaited, exit_code?, termination? }`. `started_at_ms` is in Unix milliseconds; `elapsed_ms` stops counting when the job ends. `cwd` is absent for native commands. `awaited` tells whether the agent still gets the result; a server it left running is not awaited. Use the stable `id` for `output` and `stop`; the OS may not expose a `pid`. Pass `{ finished = true }` to include stopping jobs and retained background results, newest results first.",
        &["opts"],
        |lua, opts: Option<LuaListOpts>| -> LuaResult<mlua::Table> {
            let finished = opts.is_some_and(|opts| opts.finished.unwrap_or(false));
            let procs = crate::host::try_with_session_core(|core| core.processes(finished))
                .unwrap_or_default();
            let out = lua.create_table()?;
            for (i, p) in procs.into_iter().enumerate() {
                let row = process_table(lua, &p.id, p.running)?;
                row.set("id", p.id)?;
                row.set("pid", p.pid)?;
                row.set("command", p.command)?;
                row.set("description", p.description)?;
                row.set("cwd", p.cwd.map(|cwd| cwd.to_string_lossy().into_owned()))?;
                row.set("started_at_ms", p.started_at_ms)?;
                row.set("elapsed_ms", p.elapsed_ms)?;
                row.set("awaited", p.awaited)?;
                row.set("exit_code", p.exit_code)?;
                row.set("termination", p.termination.map(|end| end.as_str()))?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;
    m.at(Home::Change).live_only_fn(
        "stop",
        "Request a stop and return immediately. The job leaves `list()` but stays in `list({ finished = true })`. A failed or unanswered request triggers an error notification. No effect without a session.",
        &["id"],
        |_, id: String| -> LuaResult<()> {
            crate::host::try_with_session_core(|core| core.stop_process(id));
            Ok(())
        },
    )?;
    m.at(Home::Change).live_only_fn(
        "detach_foreground",
        "Move every command and agent the main agent waits for to the background. Those of a native agent return to the foreground on refusal or timeout. Returns `true` if a request was sent.",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(crate::host::try_with_session_core(|core| core.detach_foreground()).unwrap_or(false))
        },
    )?;
    m.at(Home::Session).fn_(
        "output",
        "Read the latest output without draining it: `{ text, running, stopping, exit_code?, termination?, elapsed_ms, pid? }`. Output is bounded. Native commands show only the tail while running. Unknown or evicted jobs return `nil, err`.",
        &["id"],
        |lua, id: String| -> LuaResult<(Option<mlua::Table>, Option<String>)> {
            let output = crate::host::with_session_core(|core| core.process_output(&id))?;
            match output {
                Ok(out) => Ok((Some(output_table(lua, &id, out)?), None)),
                Err(error) => Ok((None, Some(error))),
            }
        },
    )?;
    {
        let s = Arc::clone(shared);
        m.private_live_only_fn(
            "__follow",
            &["id", "opts"],
            move |lua,
                  (id, _handlers): (String, FollowOpts)|
                  -> LuaResult<(LuaValue, Option<String>)> {
                let job = crate::host::with_session_core(|core| core.jobs.follow(&id))?;
                Ok(match job {
                    Ok(job) => {
                        let reader = StreamReader::spawn(s.resume_sink(), |output| {
                            forward_output(job, output)
                        });
                        (LuaValue::UserData(lua.create_userdata(reader)?), None)
                    }
                    Err(error) => (LuaValue::Nil, Some(error)),
                })
            },
        )?;
    }
    {
        let shared_spawn = Arc::clone(shared);
        m.private_live_only_fn(
            "__spawn_bg",
            &["command", "opts"],
            move |_, (command, opts): (String, Option<SpawnBgOpts>)| -> LuaResult<u64> {
                let opts = opts.unwrap_or_default();
                let (supervisor, now) = crate::host::with_session_core(|core| {
                    (core.jobs.clone(), core.clock.instant_now())
                })?;
                let cwd = shared_spawn.evaluation_cwd();
                let shell = current_shell_spec(&shared_spawn, opts.sandbox)?;
                Ok(shared_spawn.start(async move {
                    supervisor
                        .spawn_background_with_notification(
                            &command,
                            opts.description,
                            &shell,
                            &cwd,
                            now,
                            opts.notify_on_completion.unwrap_or(true),
                        )
                        .await
                        .map_err(|error| error.to_string())
                }))
            },
        )?;
    }
    {
        let s = Arc::clone(shared);
        m.private_live_only_fn(
            "__run",
            &["cmd", "args", "opts"],
            move |_,
                  (cmd, args, opts): (String, Option<Vec<String>>, Option<RunOpts>)|
                  -> LuaResult<u64> {
                let opts = opts.unwrap_or_default();
                let sandbox = sandbox_for(&s, opts.sandbox)?;
                let parsed = opts.into_process(&s.evaluation_cwd(), sandbox)?;
                let args = args.unwrap_or_default();
                let cancel = crate::lua::current_task_cancel().unwrap_or_default();
                let workspace = s.workspace();
                Ok(s.start(async move {
                    match process::run_async(workspace.as_ref(), &cmd, &args, &parsed, cancel).await
                    {
                        Ok(process::RunOutcome::Done(out)) => LuaJson::new(serde_json::json!({
                            "stdout": out.stdout,
                            "stderr": out.stderr,
                            "exit_code": out.exit_code,
                            "timed_out": out.timed_out,
                        })),
                        Ok(process::RunOutcome::Cancelled) => Err("cancelled".into()),
                        Err(err) => Err(err.to_string()),
                    }
                }))
            },
        )?;
    }
    register_children(&m, shared)?;
    Ok(())
}

/// The private backend of `smelt.process.spawn`; the Lua wrapper owns the
/// reader task and the handle.
fn register_children(m: &LuaMod, shared: &Arc<LuaShared>) -> LuaResult<()> {
    {
        let s = Arc::clone(shared);
        m.private_live_only_fn(
            "__child_spawn",
            &["cmd", "args", "opts"],
            move |_,
                  (cmd, args, opts): (String, Option<Vec<String>>, SpawnOpts)|
                  -> LuaResult<(Option<u64>, Option<u32>, Option<String>)> {
                let sandbox = sandbox_for(&s, opts.sandbox)?;
                let events = EventStream::new(s.resume_sink());
                let producer = events.clone();
                let spawned = ChildProcess::spawn(
                    s.workspace().as_ref(),
                    ProcessSpec {
                        program: cmd.clone(),
                        args: args.unwrap_or_default(),
                        cwd: child_cwd(opts.cwd, &s.evaluation_cwd()),
                        env: opts.env,
                        sandbox,
                        stdin: None,
                        kind: ProcessKind::Task,
                    },
                    move |event| {
                        let producer = producer.clone();
                        async move {
                            if matches!(event, ChildEvent::Exit(_)) {
                                producer.push(event);
                                producer.end();
                            } else {
                                // At most 16 queued chunks of 64 KiB each per child.
                                producer.push_bounded(event, 16).await;
                            }
                        }
                    },
                );
                let process = match spawned {
                    Ok(process) => process,
                    Err(error) => return Ok((None, None, Some(format!("{cmd}: {error}")))),
                };
                let pid = process.pid();
                let id = s.next_child_id.fetch_add(1, Ordering::Relaxed);
                lock(&s.children).insert(id, ChildEntry { process, events });
                Ok((Some(id), pid, None))
            },
        )?;
    }
    {
        let s = Arc::clone(shared);
        m.private_fn(
            "__child_arm",
            &["child_id", "task_id"],
            move |_, (child_id, task_id): (u64, u64)| -> LuaResult<()> {
                let events = lock(&s.children)
                    .get(&child_id)
                    .map(|entry| entry.events.clone());
                match events {
                    Some(events) => events.arm(task_id),
                    None => s
                        .resume_sink()
                        .resolve_json(task_id, serde_json::Value::Null),
                }
                Ok(())
            },
        )?;
    }
    {
        let s = Arc::clone(shared);
        m.private_fn(
            "__child_write",
            &["child_id", "data"],
            move |_, (child_id, data): (u64, mlua::LuaString)| {
                let result = lock(&s.children)
                    .get(&child_id)
                    .ok_or("stdin is closed")
                    .and_then(|entry| entry.process.write(&data.as_bytes()));
                Ok(match result {
                    Ok(()) => (Some(true), None),
                    Err(error) => (None, Some(error.to_owned())),
                })
            },
        )?;
    }
    {
        let s = Arc::clone(shared);
        m.private_fn(
            "__child_close_stdin",
            &["child_id"],
            move |_, child_id: u64| -> LuaResult<()> {
                if let Some(entry) = lock(&s.children).get_mut(&child_id) {
                    entry.process.close_stdin();
                }
                Ok(())
            },
        )?;
    }
    {
        let s = Arc::clone(shared);
        m.private_fn("__child_kill", &["child_id"], move |_, child_id: u64| {
            if let Some(entry) = lock(&s.children).get(&child_id) {
                entry.process.kill();
            }
            Ok(())
        })?;
    }
    {
        let s = Arc::clone(shared);
        m.private_fn("__child_release", &["child_id"], move |_, child_id: u64| {
            let entry = lock(&s.children).remove(&child_id);
            if let Some(entry) = entry {
                entry.events.close();
            }
            Ok(())
        })?;
    }
    Ok(())
}
