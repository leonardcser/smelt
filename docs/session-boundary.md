# Session boundary

smelt runs locally. A client presents the conversation, the harness runs it,
and the workspace supplies file and process operations. None requires a server.

| Role                                      | Owns                                   | Examples                                                    |
| ----------------------------------------- | -------------------------------------- | ----------------------------------------------------------- |
| **Client**                                | Presentation and the user              | terminal UI, an editor over ACP, the CLI                    |
| **Session** (the harness)                 | One agent's state and its model loop   | turns, history, permissions, hooks, persistence, compaction |
| **Workspace** (the execution environment) | Files and processes the agent works on | reads, writes, searches, shells                             |

```mermaid
flowchart TB
    U[Terminal UI] --> O[Control socket]
    A[ACP adapter] --> O
    D[CLI, stdio bridge, other programs] --> O
    O --> S[Session]
    H[One-shot --headless] --> S
    S --> L[Lua and request hooks]
    S --> P[OpenSession and persistence]
    S --> E[Engine]
    E --> K[Kernel] --> M[LLM]
    L --> B[Tools] --> W[Workspace]
    S --> Q[Kernel input queue]
    SDK[smelt SDK] --> K
    SDK --> M
    SDK --> B
```

## Embedding without the harness

The [Rust SDK](../crates/sdk/README.md) exposes the kernel's turn controls
without requiring Lua, storage or a running smelt process. An `Agent` holds
settings and the application holds the history. `Agent::turn`, `Agent::ask` and
`Agent::summarize` take both. A `TurnHandle` addresses one turn, never the next
one. Queueing turns, storing history and deciding when to summarize in the
background are the application's.

## The parts of smelt

A process of smelt runs one part: a session, or a UI. They share little, and
none of it knows which one it is in:

```mermaid
flowchart TB
    subgraph harness[smelt_harness]
        S["Session"] --> SC["SessionCore: engine, jobs, agents,<br>permissions, questions, MCP"]
    end
    subgraph tui[smelt_tui]
        T["TuiApp"] --> UI["Windows, prompt, transcript view"]
    end
    T --> V["smelt_viewer: the feed and<br>what waits for an answer"]
    SC --> C["Core: config, projects, signals,<br>timers, workspace, clock"]
    T --> C
    S -.-> P["Part: a Core with its Lua"]
    T -.-> P
    V <-->|feed, actions| S
```

| Type          | What it is                                                                                   |
| ------------- | -------------------------------------------------------------------------------------------- |
| `Core`        | What a session and a UI both need to run the config and its Lua.                             |
| `SessionCore` | A `Core` with what only a session has: the engine and all it tells and asks.                 |
| `Part`        | A `Core` with Lua generations of its own. Signals, timers, tasks and notices work the same.  |
| `Configured`  | A `Part` that launches, reloads and changes directory with the config of its user.           |
| `Session`     | The part that runs the agent: the conversation, its queue and turns, and its clients.        |
| `TuiApp`      | The part that a person looks at. It has no queue, turns, history or saves.                   |
| `Viewer`      | What a UI knows of the session: the last state it was told, and its own unanswered requests. |

Lua borrows its part for the duration of a callback. A function for the agent asks
for the `SessionCore`, and fails or finds nothing in a UI. The UI's copy of the transcript
is written in one place, `Replica`, from the updates of the feed.

A one-shot `--headless` run is the same `Session`. It stays for one message
(`Stay::Once`) and gives the process around it what happens as `Report`s. Nobody can
join a run that ends with its answer, so it opens no socket. The
[SDK](../crates/sdk/README.md) is a separate public facade over the kernel and the tools,
not a dependency of the harness.

## Sessions and UIs

A session needs no UI. It runs in a process of its own and never draws. A UI is
another process that follows it, on the same machine or not.
[Sessions and UIs](session-ui-split.md) has the design: what belongs to which side,
the feed, reloads and restarts.

Two settings belong to the session:

| Setting      | Question                    | Values                                                                                             |
| ------------ | --------------------------- | -------------------------------------------------------------------------------------------------- |
| `unattended` | What if it needs the user?  | Wait for an answer (default), or deny and offer no tool that asks                                  |
| `background` | What if its last UI leaves? | End once the agent stops or needs the user (default), or run on (`--detached`, or after `/detach`) |

A [local controller](docs/guide/control.md) finds the process that owns a session
through public status and sends that owner one operation per connection. Those and the
operations of a UI go through one dispatcher, in `smelt_harness::control`, and all input
through [one queue](#one-queue). Neither discovery nor reading a conversation opens a
second writer. The commands of a session reach only its [door](#the-door), which is
separate from this endpoint.

smelt owns the protocol, its permissions, the Unix socket and
`smelt control --stdio`, which other machines reach over SSH. A gateway that adds
TLS, logins or browsers belongs outside smelt and relays the same messages.

## Addressing any session

Any program or plugin can start a session, give it work, read it and stop it.
Rust provides session handles and receipts. Lua decides who works for whom, so
Rust never learns the words parent, worker or team.

| Primitive   | What it is                                                                                             |
| ----------- | ------------------------------------------------------------------------------------------------------ |
| **Session** | A saved conversation with a stable ID. At most one process owns it.                                    |
| **Host**    | A place where sessions live: this machine, another one, or what a sandboxed command may use of it.     |
| **Handle**  | Names a session by its address, whether it is this one, runs elsewhere or is only saved.               |
| **Receipt** | Names one submission. Any process can check, await or cancel it, more than once.                       |
| **Events**  | Lossy live hints. After a gap, read the turn log.                                                      |
| **Start**   | Launches an owner that outlives its caller, gives it a task and returns its session ID and receipt.    |
| **Store**   | `smelt.state.persistent`: named values with atomic updates, for a plugin's records.                    |

```mermaid
flowchart TB
    Policy[Plugins: delegate, panel, pool, reviewer] --> Handle
    Rust[Rust programs] --> Handle
    CLI[smelt session, smelt control --stdio] --> Handle
    Handle[smelt_control::Client] --> Host{Which host?}
    Host -->|another| Bridge[smelt control --stdio there] --> Handle
    Host -->|this one| Resolve{Who owns this ID?}
    Resolve -->|a process| Socket[Control socket]
    Resolve -->|nobody| Saved[(Saved session)]
    Socket --> There[Its session loop]
    There --> Saved
```

`Client` looks up the owner for each request, so it keeps working after a
restart. Only this lookup knows where a session runs. The CLI, the stdio bridge
and Lua's `smelt.sessions` share it. `smelt-control` has no engine, Lua or
storage dependency. `smelt_core::sessions` adds the reader of saved sessions.

An address is `<id>`, or `<host>/<id>` for another machine, by the name that
`ssh` has for it on the machine that is asked. `a/b/<id>` goes through `a` to `b`.
There is no list of machines, no cluster and no service: a machine answers for
its own sessions over a connection that whoever asks opens. Nothing above
`Host` tells the machines apart, so callers must not assume that a session
shares their files. Agents reach only the machines that the user listed.

```rust
let host = smelt_core::sessions::host(SessionStorage::new(state_dir), launcher);
let client = host.find("dev-vm/6fe1c5a2").await?;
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

- **Saved reads:** Turns, submissions and messages come from the saved session
  when no owner answers. The writer lock tells a running turn from one whose
  process died, which counts as failed. One message cursor works before and
  after the owner exits. The log keeps the latest 128 turns, so a plugin that
  needs an answer for longer copies it.
- **Starting:** `Host::start` runs `smelt --detached` in a session of its own
  and returns once that process accepts requests. A failed start returns the
  reason and leaves no process. A missing directory is an error, never replaced
  by another. With `idle_exit` the owner exits after that many seconds without
  work and without a UI, otherwise it runs until stopped. Requests that only read or change it
  are not work. Resuming a session that already runs returns it as it is, so
  "use it, start it if needed" is one call. A running owner keeps its binary;
  the next start uses the installed one. A retry key names the session after its
  starter and the key, so starting again finds it, and the task it already got.
- **Started by:** A session records the ID of the one that started it. It is a
  label to list by, like `from` on a submission, and gives no rights.
- **Ending:** An idle owner accepts `stop` and `restart` even while it still
  saves, and finishes the save before it exits. It refuses while it has work or
  after a failed save.
- **Ended by:** The owner saves who ended it with its last save, as `ended`. While it runs,
  that is `null`, so a session that nobody owns and that says `null` crashed. A turn that
  was cancelled keeps by whom in the turn log. Neither gives rights.
- **Access:** From Lua, a started session never gets more access than its
  caller, and works only where its caller may. A resumed one brings its attached
  projects, so they count too. Sandboxed commands cannot reach the control sockets below `full`
  mode, only the [door](#the-door). Plugins can, because they run inside smelt. This does not isolate other
  programs of the same user. Each submission records who sent it. That is a
  label, not proof.
- **Owner:** The session runs an operation once its endpoint let it in. A
  literal turn stays a turn even without a waiter. Steering is a separate input.
  Dropping an unstarted reply withdraws only that submission. The engine binds its
  turn ID at acceptance.
- **Identity:** A session ID names the conversation, a submission ID one input
  and a turn ID one run. The turn log in the session store links them, so
  results and retry keys survive a restart. So does the queue, which is saved with
  the session. It waits for the user after a crash.
  Waiting does not consume a result. `withdraw` removes the exact queued input
  or checks that its turn is still current. Never infer completion from `last`.
- **Reading:** `smelt_session::conversation::Query` is the only conversation
  reader. `saved` reads a committed store snapshot. `live` captures a page for
  `finish` off the owner thread. Choose the view deliberately and authorize
  each page before reading. A cursor is not permission to read a session.
- **Authority:** `send` speaks as the user. `message` speaks as another agent
  and is all that a session without control accepts. Control is for trusted
  callers, not a delegation grant. Changes that widen what a session may do
  wait for a signature over the exact request, and a Lua command that needs one
  fails instead of pausing.

### The door

Each session process has one more socket, which its own commands reach also
from the sandbox. Any of them may mark the work as completed
(`smelt session complete`). To do more, a command needs a pass: a random key in
its environment that the plugin behind the tool call asks for. With it, the
command sends the same `Start` and `Operation` as any client, and the door
checks them:

- **Which sessions:** Only those that this pass started.
- **Which operations:** Those that give work, read results or stop it. Not
  those that could widen what a session may do.
- **How much:** At most the access of the session that runs the command, and
  as many sessions as the pass allows. Work beyond the limit waits.
- **How long:** The pass ends with the command, which also cancels its work and
  ends its sessions, unless a UI shows them.

The CLI uses the door whenever its environment has a pass, so a script reads
the same inside and outside smelt.

### Side questions

Control clients, `/btw` and `ask` on a Lua handle use the same question operation, with
the current model and inherited history. Answers are not turns, observer events or
history entries. `/btw` chooses its own prompt and preferred model and streams the answer
to a dialog.

### Changing it

- `Operation` is the only list of operations. A new one is an entry there, its
  handler and a documented Lua method.
- Only add to the wire format. An older owner answers `unsupported` and an
  older observer skips events it does not know.
- Only add to saved data, as optional fields or new tables. See "Versioning and
  breaking changes" in `RELEASE.md`.
- Start in Lua. Move something to Rust when two unrelated plugins need it or
  Lua cannot do it safely. If a plugin needs Rust to know its roles, the
  boundary is wrong.
- Two pairs look alike but stay separate. Sandboxed commands must reach the
  door but not the control socket. SDK receipts return an in-memory outcome and
  have no storage.

Left out until there is a need:

| Idea                                           | Revisit when                                                         |
| ---------------------------------------------- | -------------------------------------------------------------------- |
| Built-in work queue, links or groups           | Two plugins copy the same store code                                 |
| Grants for callers other than a command        | Someone runs sessions that must not trust each other                 |
| A daemon or scheduler                          | Work must start with no smelt process running                        |
| Forking a live session's context into a worker | A plugin needs it. `smelt.session.fork_aside` copies the current one |

## Running the session

The main loop of a session takes engine events, Lua, requests and commands between
turns, while it prepares a request and during foreground shell work. `RequestInput`
prepares model history and expands file references from a snapshot. Cancelling
preparation stops submission without waiting for a blocking read to return.
Only an accepted submission updates the session's read cache. A cancelled or
stale worker cannot authorize an edit.

The active turn has one owner, `session::turn`. A turn ID names one run and is never used
again. A native session failure between turns cannot
end the next prompt.

### One queue

Prompts, commands, submissions and notes wait in one `InputQueue`,
which also tracks steering until the engine confirms or returns it. Input the
user typed goes back to the UI it came from after a cancelled or failed turn. Input from
a program was accepted with a receipt, so it stays queued and runs next. A
session that can resume a limited turn holds the queue until it does. The
request hooks decide whether compaction hands off to a queued request. A
handoff finishes the turn normally without committing unsent steering inputs.

`PendingHistory` coalesces named context and mode changes, matches engine
acknowledgements and decides which notes survive cancellation or trigger a
follow-up. They show in the transcript from the start, as entries that wait.

### Choices

The launch options `--model`, `--mode` and `--reasoning-effort` choose what the
process starts with. A choice made later, by the user, a client or Lua, stays
when the config is resolved again.

On resume, `SessionCore::session_selections` filters the stored choices against
explicit launch options. The model is restored before the reasoning effort. A headless
run keeps the permission mode it was started with.

### Approvals

The session decides by policy first. Only calls the policy leaves to the user become a
request in the feed, which any UI answers. In an `unattended` session the policy decides
alone, and a headless run denies them.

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
  the workspace of `PartServices`.
- The `JobSupervisor`, `@file` expansion, and the session's `!` commands.

Language servers and their edits, git, path canonicalization, worktree
management and `smelt.fs.watch` still use the local host.

## Lifetime and isolation

A process runs one conversation. `/clear`, `/resume` and `/fork` start the next session
in a process of its own and send the UI there, so approvals and observed files never
carry over. Lua request replies belong to the pending hook, not to the thread
running it.

Only one process writes a stored session. Another one that opens it is read-only
until the writer ends, and then reads the session again. Forking copies the stored
session without reading the full history. A read-only session can also keep its unsaved
changes in the copy without writing to the source. Rewind restores the mode and checkpoint at the selected prompt.
It changes history, not files on disk. Session approvals and file observations
remain in effect because this is still the same conversation.
