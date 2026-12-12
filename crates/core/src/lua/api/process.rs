//! `smelt.process` - process helpers backed by the shell job supervisor.

use mlua::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::child_process::ChildEvent;
use crate::child_process::ChildProcess;
use crate::lua::children::ChildEntry;
use crate::lua::doc::Tier;
use crate::lua::event_stream::EventStream;
use crate::lua::module::LuaMod;
use crate::lua::shared::lock;
use crate::lua::LuaShared;
use smelt_tools::process;
use smelt_tools::workspace::{ProcessKind, ProcessSpec};

/// The sandbox for a command: the one of the tool call that starts it (see
/// `smelt.sandbox`), unless `opts.sandbox` is false.
fn sandbox_for(
    shared: &LuaShared,
    opts: Option<&mlua::Table>,
) -> LuaResult<Option<smelt_sandbox::Policy>> {
    let confined = match opts {
        Some(opts) => opts.get::<Option<bool>>("sandbox")?.unwrap_or(true),
        None => true,
    };
    if !confined {
        return Ok(None);
    }
    super::sandbox::current(shared, None)
}

/// The shell the settings pick, with the session's environment. Commands
/// run unconfined in it until given a sandbox.
pub(super) fn configured_shell() -> process::ShellSpec {
    let (shell, env) = crate::host::try_with_core(|core| {
        (
            core.config.settings.shell.clone(),
            core.session_control.shell_env(),
        )
    })
    .unwrap_or_default();
    let mut words = shell.split_whitespace().map(String::from);
    let mut spec = match words.next() {
        Some(program) => process::ShellSpec {
            program,
            args: words.collect(),
            ..Default::default()
        },
        None => process::ShellSpec::default(),
    };
    spec.env = env;
    spec
}

fn current_shell_spec(
    shared: &Arc<LuaShared>,
    opts: Option<&mlua::Table>,
) -> LuaResult<process::ShellSpec> {
    Ok(process::ShellSpec {
        sandbox: sandbox_for(shared, opts)?,
        ..configured_shell()
    })
}

fn output_table(lua: &Lua, out: process::JobOutput) -> LuaResult<mlua::Table> {
    let t = lua.create_table()?;
    t.set("text", out.text)?;
    t.set("running", out.running)?;
    if let Some(code) = out.exit_code {
        t.set("exit_code", code)?;
    }
    if let Some(termination) = out.termination {
        t.set("termination", termination.as_str())?;
    }
    if let Some(pid) = out.pid {
        t.set("pid", pid)?;
    }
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
    m.fn_(
        "list",
        "Return running shell jobs as rows of `{ id, pid?, command, elapsed_ms }`, followed by the shell commands a native agent such as Claude Code runs inside its own process. `id` is an opaque stable job ID; `pid` is present when the OS exposes the top-level child PID.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let procs = crate::host::try_with_core(|core| core.processes()).unwrap_or_default();
            let out = lua.create_table()?;
            for (i, p) in procs.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("id", p.id)?;
                if let Some(pid) = p.pid {
                    row.set("pid", pid)?;
                }
                row.set("command", p.command)?;
                row.set("elapsed_ms", p.elapsed_ms)?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;
    m.live_only_fn(
        "stop",
        "Stop the shell job `id`, or ask the native agent to stop its shell command `id`. Returns at once: `list` leaves the process out, and an error notification reports a stop that fails or gets no answer. No-op when no host is installed.",
        &["id"],
        |_, id: String| -> LuaResult<()> {
            crate::host::with_core(|core| core.stop_process(id));
            Ok(())
        },
    )?;
    m.live_only_fn(
        "detach_foreground",
        "Stop following the most recently started detachable foreground job and leave the same supervisor-owned job running in the background. Without one, moves the native agent's foreground shell commands and agents to the background, where their transcript blocks show them at once; they return, with an error notification, when the agent refuses or does not answer. Returns true when a detach request was sent.",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(crate::host::try_with_core(|core| core.detach_foreground_process()).unwrap_or(false))
        },
    )?;
    m.fn_(
        "output",
        "Return the bounded output snapshot for supervised job `id` without draining it. Returns `{ text, running, exit_code?, termination?, elapsed_ms, pid? }`, or `nil, err` when the job does not exist or its completed snapshot has been evicted. A native agent's shell command shows the end of its output while it runs.",
        &["id"],
        |lua, id: String| -> LuaResult<(Option<mlua::Table>, Option<String>)> {
            let output = crate::host::try_with_core(|core| core.process_output(&id))
                .ok_or_else(|| mlua::Error::external("process.output: app unavailable"))?;
            match output {
                Ok(out) => Ok((Some(output_table(lua, out)?), None)),
                Err(error) => Ok((None, Some(error))),
            }
        },
    )?;
    {
        let shared_spawn = Arc::clone(shared);
        m.private_live_only_fn(
            "__start_spawn_bg",
            &["task_id", "command", "opts"],
            move |_,
                  (task_id, command, opts): (u64, String, Option<mlua::Table>)|
                  -> LuaResult<()> {
                let notify = match &opts {
                    Some(opts) => opts.get::<Option<bool>>("notify_on_completion")?,
                    None => None,
                };
                let (supervisor, now) = crate::host::try_with_core(|core| {
                    (core.jobs.clone(), core.clock.instant_now())
                })
                .ok_or_else(|| mlua::Error::external("process.spawn_bg: app unavailable"))?;
                let cwd = shared_spawn.evaluation_cwd();
                let shell = current_shell_spec(&shared_spawn, opts.as_ref())?;
                let sink = shared_spawn.resume_sink();
                tokio::spawn(async move {
                    let payload = match supervisor
                        .spawn_background_with_notification(
                            &command,
                            &shell,
                            &cwd,
                            now,
                            notify.unwrap_or(true),
                        )
                        .await
                    {
                        Ok(id) => serde_json::json!({ "id": id }),
                        Err(error) => serde_json::json!({ "err": error.to_string() }),
                    };
                    sink.resolve_json(task_id, payload);
                });
                Ok(())
            },
        )?;
    }
    {
        let s = Arc::clone(shared);
        m.private_live_only_fn(
            "__start_run",
            &["task_id", "cmd", "args", "opts"],
            move |_,
                  (task_id, cmd, args, opts): (
                u64,
                String,
                Option<Vec<String>>,
                Option<mlua::Table>,
            )|
                  -> LuaResult<()> {
                let runtime_cwd = s.evaluation_cwd();
                let mut parsed = parse_run_options(opts.as_ref(), &runtime_cwd)?;
                parsed.sandbox = sandbox_for(&s, opts.as_ref())?;
                let args = args.unwrap_or_default();
                let cancel = crate::lua::current_task_cancel().unwrap_or_default();
                let sink = s.resume_sink();
                let workspace = s.workspace();
                tokio::spawn(async move {
                    let payload =
                        match process::run_async(workspace.as_ref(), &cmd, &args, &parsed, cancel)
                            .await
                        {
                            Ok(process::RunOutcome::Done(out)) => serde_json::json!({
                                "stdout": out.stdout,
                                "stderr": out.stderr,
                                "exit_code": out.exit_code,
                                "timed_out": out.timed_out,
                            }),
                            Ok(process::RunOutcome::Cancelled) => {
                                serde_json::json!({ "__cancelled": true })
                            }
                            Err(err) => serde_json::json!({ "err": err.to_string() }),
                        };
                    sink.resolve_json(task_id, payload);
                });
                Ok(())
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
                  (cmd, args, opts): (String, Option<Vec<String>>, Option<mlua::Table>)|
                  -> LuaResult<(Option<u64>, Option<u32>, Option<String>)> {
                let (cwd, env) = parse_cwd_env(opts.as_ref(), &s.evaluation_cwd())?;
                let sandbox = sandbox_for(&s, opts.as_ref())?;
                let events = EventStream::new(s.resume_sink());
                let producer = events.clone();
                let spawned = ChildProcess::spawn(
                    s.workspace().as_ref(),
                    ProcessSpec {
                        program: cmd.clone(),
                        args: args.unwrap_or_default(),
                        cwd,
                        env,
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
                Ok((result.is_ok(), result.err().map(str::to_owned)))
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

fn parse_run_options(
    opts: Option<&mlua::Table>,
    runtime_cwd: &Path,
) -> LuaResult<process::Options> {
    let (cwd, env) = parse_cwd_env(opts, runtime_cwd)?;
    let Some(t) = opts else {
        return Ok(process::Options {
            cwd,
            env,
            timeout: None,
            stdin: None,
            max_output_bytes: None,
            sandbox: None,
        });
    };

    let max_output_bytes = t.get::<Option<usize>>("max_output_bytes")?;
    if max_output_bytes.is_some_and(|limit| limit == 0 || limit > process::MAX_OUTPUT_BYTES) {
        return Err(mlua::Error::external(format!(
            "max_output_bytes must be between 1 and {}",
            process::MAX_OUTPUT_BYTES
        )));
    }

    Ok(process::Options {
        cwd,
        env,
        timeout: t
            .get::<Option<u64>>("timeout_ms")?
            .map(Duration::from_millis),
        stdin: t.get::<Option<String>>("stdin")?,
        max_output_bytes,
        sandbox: None,
    })
}

/// `opts.cwd`, relative to the runtime cwd and defaulting to it, and the
/// extra environment `opts.env`.
fn parse_cwd_env(
    opts: Option<&mlua::Table>,
    runtime_cwd: &Path,
) -> LuaResult<(PathBuf, HashMap<String, String>)> {
    let Some(t) = opts else {
        return Ok((runtime_cwd.to_path_buf(), HashMap::new()));
    };
    let mut env = HashMap::new();
    if let Some(e) = t.get::<Option<mlua::Table>>("env")? {
        for pair in e.pairs::<String, String>() {
            let (k, v) = pair?;
            env.insert(k, v);
        }
    }
    let cwd = t
        .get::<Option<String>>("cwd")?
        .map(PathBuf::from)
        .map(|cwd| {
            if cwd.is_absolute() {
                cwd
            } else {
                runtime_cwd.join(cwd)
            }
        })
        .unwrap_or_else(|| runtime_cwd.to_path_buf());
    Ok((cwd, env))
}
