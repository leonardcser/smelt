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
    G[Other local clients] --> C
    C --> S[Session command loop]
    S --> R[Session runtime]
    T[TUI frame loop] --> R
    R --> L[Lua and request hooks]
    R --> P[OpenSession and persistence]
    R --> E[Engine]
    E --> K[Kernel] --> M[LLM]
    L --> B[Tools] --> W[Workspace]
    SDK[smelt SDK] --> K
    SDK --> M
    SDK --> B
```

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

The channel loop services engine events, Lua and commands between turns,
while preparing a request and during foreground shell work. `RequestInput`
prepares model history and expands file references from a snapshot. Cancelling
preparation stops submission without waiting for a blocking read to return.
Only an accepted submission updates the session's read cache. A cancelled or
stale worker cannot authorize an edit.

`InputQueue` keeps client payloads through steering, withdrawal and interruption.
A client that needs editable queued input can keep its own replay data in the
payload. This is separate from the command loop's FIFO of deferred operations,
which also orders session switches and shell commands. The request hooks decide
whether compaction hands off to a queued request. A handoff finishes the turn
normally without committing unsent steering inputs.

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

| Command                               | Effect                                                                 |
| ------------------------------------- | ---------------------------------------------------------------------- |
| `send(prompt)`                        | Runs a turn; ends with `SessionEvent::TurnEnded`                       |
| `control(TurnControl)`                | Steers a request, withdraws steers by ID, or cancels the running turn  |
| `cancel()`                            | Cancels the running turn; idle sessions ignore controls                |
| `list(query)`                         | Browses stored sessions without replacing the open one                 |
| `answer(request_id, approval)`        | Answers `SessionEvent::Approval`                                       |
| `set_mode(name)`                      | Switches mode from the next turn                                       |
| `open(Open::New \| Open::Resume(id))` | Replaces the open stored session                                       |
| `open(Open::Fork)`                    | Saves a nonempty persistent session and continues a copy               |
| `rewind(index)`                       | Removes the user prompt at that history index and everything after it  |
| `info()`, `history()`                 | Reads the session                                                      |
| `shell(command, stdout, stderr)`      | Streams a `!` command to two async writers. Drop the future to cancel. |
| `attach()`                            | Makes this client the one the session reports to                       |
| `close()`                             | Saves, waits until durable, ends the session                           |

| Event                       | Meaning                                                            |
| --------------------------- | ------------------------------------------------------------------ |
| `Output(SessionOutput)`     | A turn event or a report about the session, including child agents |
| `Approval(ApprovalRequest)` | A call the policy leaves to the user                               |
| `Notice { kind, body }`     | Something to tell the user                                         |
| `TurnEnded(TurnEnd)`        | The turn ended: completed, interrupted, failed or never started    |

The session exposes `SessionOutput::Turn(TurnEvent)` and session reports,
not `EngineEvent`. Tool dispatch, evaluation, core tool results and permission
requests stay in the harness, including inside child-agent output. The JSON
printer serializes reports without an extra wrapper.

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
