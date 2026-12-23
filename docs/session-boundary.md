# Session boundary

smelt runs locally. A client presents the conversation, the harness runs it,
and the workspace supplies file and process operations. None requires a server.

| Role                                      | Owns                                   | Examples                                                    |
| ----------------------------------------- | -------------------------------------- | ----------------------------------------------------------- |
| **Client**                                | Presentation and the user              | TUI, headless output, ACP                                   |
| **Session** (the harness)                 | One agent's state and its model loop   | turns, history, permissions, hooks, persistence, compaction |
| **Workspace** (the execution environment) | Files and processes the agent works on | reads, writes, searches, shells                             |

```mermaid
flowchart TB
    H[Headless] --> C[SessionHandle / SessionEvents]
    A[ACP] --> C
    G[Other embedded clients] --> C
    D[Local CLI or stdio bridge] --> O[Opt-in owner socket]
    O -->|headless| S
    O -->|terminal| T
    C --> S[Session command loop]
    S --> R[Session runtime]
    T[TUI frame loop] --> R
    R --> L[Lua and request hooks]
    R --> P[OpenSession and persistence]
    R --> E[Engine]
    E --> K[Kernel] --> M[LLM]
    L --> B[Tools] --> W[Workspace]
    R --> Q[Kernel input queue]
    SDK[smelt SDK] --> K
    SDK --> M
    SDK --> B
```

## Embedding without the harness

The [Rust SDK](../crates/sdk/README.md) exposes the kernel's turn controls
without requiring Lua, storage or a running smelt process. Use `Agent::turn`
for application-owned history, `Agent::conversation` for sequential chat or
`Agent::session` for a bounded FIFO with a caller-run driver. A `TurnHandle`
addresses one turn, never the next one. Side questions use a history snapshot.

`smelt_sdk::Receipt` is cloneable. `state()` follows one submission, `cancel()`
withdraws queued work or signals its exact turn, and repeated `wait()` calls
return the same `Arc<Outcome>`. The harness delivers a `TurnAnswer` instead of
an engine outcome. Both observe one submission, not the next turn to finish.
The SDK queues whole turns and leaves steering to the host.

## Two ways to drive the harness

Use the handle for a new client. The launcher creates the runtime, so the
client does not need an engine, Lua, a storage writer or access to `Core`.
Headless and ACP both use this path. The SDK is a separate public facade over
the same libraries, not a dependency of this harness.

The TUI embeds the driver synchronously. It lends the app to Lua for the
duration of a callback and applies history to a transcript in the same frame.
`SessionFrontend` is this internal host contract, not the API for adding
another client. `SessionRuntime` owns the active turn identity even while a
frame borrows the TUI's rendering state. Replacing its conversation invalidates
callbacks without recycling turn IDs. `session_host` submits turns, checks
event ownership, applies usage, tracks tool work, decides permissions, runs
request hooks and records the terminal outcome. A native session failure
between turns cannot end the next prompt. The record log is `TranscriptDocument`
in the TUI and `NoRecords` in the channel loop.

A [local controller](docs/guide/control.md) is not a third driver. It finds
the process that owns a session through public status and sends that owner one
operation per connection. Both loops use one dispatcher, in
`smelt_harness::control`, for reads, side questions, slash commands and
permission checks, and one [scheduler](#one-queue) for input. Neither
discovery nor reading a conversation attaches an event receiver or opens a
second writer. The restricted workflow completion socket inherited by tools is
separate from this endpoint.

smelt owns the protocol, its permissions, the Unix socket and
`smelt control --stdio`, which a remote controller reaches over SSH. A gateway
that adds TLS, logins, browsers or several machines belongs outside smelt and
relays the same messages.

## Building on live sessions

`smelt_control::Client` addresses one session by its ID and looks up the owner
for each request, so it keeps working after a restart. The writer lock allows
one owner per session. The CLI, the stdio bridge and Lua's `smelt.sessions`
share this crate. It has no engine, Lua or storage dependency.

```rust
let client = smelt_control::Client::connect(session)?;
let mut stream = client.events().await?;
let status = client.status().await?;
let job = client.submit_keyed("Review the parser", "review-1").await?;
let state = job.state().await?;
let answer = job.wait().await?;
```

Use `client.submit(text)` without a retry key. Keep `job.id()` to reattach with
`client.receipt(id)`. A retry key only deduplicates sends. Inspect, wait and
cancel by the exact submission ID so a reused key cannot redirect a caller to
a later turn.

For a channel owner, `SessionHandle::snapshot()`, `observe()` and `ask()` work
without enabling control. `snapshot.report.activity` includes the active turn,
queue depth, history count and most recent finish ID and timestamp. Each observer
has its own bounded, lossy stream of public events. After a gap, refresh the
snapshot and call `turns(after, limit)` on `SessionHandle` or `Client`. The
returned summaries are the same values as `Event::Ended`. Use `turn(id)` for
the answer. Check `expired_through` before advancing the cursor. Switching
documents closes the stream. Only `attach()` replaces the primary client for
approvals.
Native callers, control clients and `smelt.session.ask` use the same private
question operation with the current model and inherited history. Answers are
not turns, observer events or history entries. `/btw` chooses its own prompt
and preferred model and streams the answer to a dialog.

- **Owner:** `session_host::operations` handles already authorized work. A
  literal turn stays a turn even without a waiter. Steering is a separate input.
  The frontend schedules actions on its own loop. Dropping an unstarted reply
  withdraws only that submission. The engine binds its turn ID at acceptance.
- **Identity:** A session ID names the conversation, a submission ID one input
  and a turn ID one run. The turn log in the session store links them, so
  results and retry keys survive a restart. Input that has not become a turn is
  known only to its owner. Waiting does not consume a result. `withdraw`
  removes the exact queued input or checks that its turn is still current.
  Never infer completion from `last`.
- **Reading:** `smelt_session::conversation::Query` reads a committed store
  snapshot with `saved`, or captures a live page with `live` for `finish` off
  the owner thread. Choose display or content deliberately. Authorize each
  page before reading. A cursor is not permission to read a session.
- **Authority:** `send` speaks as the user. `message` speaks as another agent
  and is all that a session without control accepts. Control is for trusted
  callers, not a delegation grant. Changes that widen what a session may do
  wait for a signature over the exact request, and a Lua command that needs one
  fails instead of pausing.

## Driving the owner

The channel loop services engine events, Lua and commands between turns,
while preparing a request and during foreground shell work. `RequestInput`
prepares model history and expands file references from a snapshot. Cancelling
preparation stops submission without waiting for a blocking read to return.
Only an accepted submission updates the session's read cache. A cancelled or
stale worker cannot authorize an edit.

### One queue

`session_host::schedule` decides what runs next for both loops. Prompts,
commands, submissions, notes and session switches wait in one `InputQueue`,
which also tracks steering until the engine confirms or returns it. Input the
user typed goes back to them after a cancelled or failed turn. Input from a
program was accepted with a receipt, so it stays queued and runs next. A
frontend that can resume a limited turn holds the queue until it does. The
request hooks decide whether compaction hands off to a queued request. A
handoff finishes the turn normally without committing unsent steering inputs.

`PendingHistory` coalesces named context and mode changes, matches engine
acknowledgements and decides which notes survive cancellation or trigger a
follow-up. The TUI renders these notes and schedules interactive submissions,
background loads and writer handoffs. It stages provisional transcript blocks
and restores the editor on failure.
Its Lua runtime serves keymaps, dialogs and rendering. It is an embedded host,
not a channel client.

## The session

`smelt_harness::session` runs one session: its `Core`, its Lua runtime and its
open stored session. A client holds a `SessionHandle` and reads
`SessionEvents`.

```rust
let (session, handle, events) = Session::new(core, lua, persistence);
// The session runs until every handle is gone or one closes it.
tokio::join!(session.run(), client(handle, events));
```

| Command                                                                   | Effect                                                                 |
| ------------------------------------------------------------------------- | ---------------------------------------------------------------------- |
| `send(prompt)`                                                            | Returns its `TurnReceipt`; also emits `SessionEvent::TurnEnded`        |
| `control(TurnControl)`                                                    | Steers a request, withdraws steers by ID, or cancels the running turn  |
| `cancel()`                                                                | Cancels the running turn; idle sessions ignore controls                |
| `list(query)`                                                             | Browses stored sessions without replacing the open one                 |
| `answer(request_id, approval)`                                            | Answers `SessionEvent::Approval`                                       |
| `set_mode(AgentMode)`                                                     | Switches to a registered mode from the next turn                       |
| `set_model(key)`, `set_reasoning(ReasoningEffort)`, `set_fast_mode(bool)` | Changes model selection and inference settings                         |
| `attach_project(path)`, `detach_project(path)`                            | Changes project membership                                             |
| `grant_directory(path, DirectoryAccess)`, `revoke_directory(path)`        | Updates independent directory grants                                   |
| `open(Open::New \| Open::Resume(id))`                                     | Replaces the open stored session                                       |
| `open(Open::Fork)`                                                        | Saves a nonempty persistent session and continues a copy               |
| `rewind(index)`                                                           | Removes the user prompt at that history index and everything after it  |
| `info()`, `history()`                                                     | Reads the session                                                      |
| `shell(command, stdout, stderr)`                                          | Streams a `!` command to two async writers. Drop the future to cancel. |
| `attach()`                                                                | Makes this client the one the session reports to                       |
| `close()`                                                                 | Saves, waits until durable, ends the session                           |

| Event                       | Meaning                                                            |
| --------------------------- | ------------------------------------------------------------------ |
| `Output(EngineEvent)`       | A turn event or a report about the session, including child agents |
| `Approval(ApprovalRequest)` | A call the policy leaves to the user                               |
| `Notice { kind, body }`     | Something to tell the user                                         |
| `TurnEnded(TurnEnd)`        | The turn ended: completed, interrupted, failed or never started    |

The native handle is a trusted owner API. `SessionOps` is the part of the
frontend that applies typed changes to a live session. The handle and direct
controller methods use it without entering Lua. Lua setters borrow the same
operations during a callback. Native callers need not construct command lines.

On resume, `Core::session_selections` filters the stored choices against
explicit launch options. Both frontends restore the model before reconciling
reasoning effort. Only the TUI restores the saved permission mode. A channel
client keeps its current mode across session switches.

`Output` carries turn events and session reports. Tool dispatch, evaluation
and permission requests stay in the harness, including those of a child
agent. The JSON printer writes each event as it is.

The session decides approvals by policy first. Only calls the policy leaves
to the user reach the client, which may answer at once (headless denies) or
later (ACP asks its editor). A client that attaches is asked again about the
calls still waiting.

## The workspace

`smelt_tools::workspace::Workspace` supplies file and process operations to
the tools and Lua. It is not a sandbox or a remote execution API.

| Operation                                    | Notes                                                                          |
| -------------------------------------------- | ------------------------------------------------------------------------------ |
| `metadata`, `read`, `read_dir`               | `read` returns the bytes, whole size and an opaque revision                    |
| `write(path, bytes, condition)`              | `Always`, `Create`, or `Unchanged(revision)`; returns the new revision         |
| `create_dir_all`, `remove`, `rename`, `copy` |                                                                                |
| `glob(pattern, dir, limits)`                 | Honors `.gitignore`                                                            |
| `spawn(ProcessSpec)`                         | A `Task` ends when dropped; a `Job` gets its own scope and outlives its handle |

A spawned `Process` gives its output streams, its exit, `terminate`, a
`Terminator` usable from anywhere, and `settle`, which waits for all it
started to end and reports running out of memory.

`LocalWorkspace` is this machine. It runs jobs in a systemd user scope where
one is available, else as a process group. File revisions use the full
modification time and size. On Unix they also include the device, inode and
change time. Writes check the revision under an advisory lock on Unix.
This detects common races, not arbitrary writes by non-cooperating processes.

Policy stays with the session. The `FileStateCache` of what the model has
read decides whether an edit may run; the workspace only checks that the file
is still as read. The `JobSupervisor` keeps job bookkeeping (following,
detaching, notifications) and starts jobs in the workspace.

Who reaches it:

- The built-in tools, through `Env::workspace`. SDK callers can use
  `Toolset::builtin_in(Env::in_workspace(cwd, workspace))` or select tools
  individually with `Toolset::new(env).with(tool)`.
- Lua, through `smelt.fs`, `smelt.process.run` and the notebook tools, from
  the workspace of `SessionServices`.
- `Core::workspace` and its `JobSupervisor`, `@file` expansion, and the
  session's `!` commands.

`CoreOptions::new` gets the frontend and workspace from the same Lua services.
Language servers and their edits, git, path canonicalization, worktree
management and `smelt.fs.watch` still use the local host.

## Lifetime and isolation

There is one event receiver at a time. Keep a handle alive between clients.
`attach` replaces the receiver and repeats outstanding approvals, not prior
output. Read `history` for the current document. Dropping the last handle
cancels an active turn, discards queued work and closes the session.

The channel loop claims the candidate writer before reading a persistent
session. A failed load leaves the original history and permissions in place.
A switch clears session approvals and observed files. Turn numbers never go
backwards on the same engine connection, even when the next document has no
history. Lua request replies belong to the pending hook, not to the thread
running it.

Forking copies the stored session without reading the full history. The
channel loop keeps the source writer until the copy is ready. A read-only
TUI can also preserve unsaved changes in the copy without writing to the
source. Rewind restores the mode and checkpoint at the selected prompt.
It changes history, not files on disk. Session approvals and file observations
remain in effect because this is still the same conversation.
