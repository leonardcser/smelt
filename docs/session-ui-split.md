# Sessions and UIs

How a session runs without a UI, and how any number of UIs show it from anywhere.
[Session boundary](session-boundary.md) describes the session itself. The
[protocol reference](docs/reference/control-protocol.md#show-a-session) lists every
message.

## The rule

> Would this still have to happen if nobody was watching?

Yes: it belongs to the **session**. No: it belongs to the **UI**.

| Session                                | UI                                      |
| -------------------------------------- | --------------------------------------- |
| tools, permissions, hooks              | theme, layout, status line              |
| system prompt, models, modes           | keys, mouse, prompt editing             |
| compaction, goals, automatic follow-up | drawing tools, dialogs and pickers      |
| history, saves, the input queue        | draft, scroll position, folds, search   |
| plugin state that both sides need      | clipboard, links, desktop notifications |

A session is one process with one conversation. It never draws. A UI is another
process, on the same machine or not, and holds nothing the session needs.

`smelt` in a terminal is a UI. It starts its session as a process of its own, or
joins one that runs. `/clear`, `/resume` and `/detach` point the UI at another
session or at none. Several UIs can show a session. Each has its own draft, scroll
position and folds, and they share the queue.

Two processes on one machine talk over a Unix socket, or a named pipe on Windows.
`--headless` needs no UI and
[runs the session itself](session-boundary.md#the-parts-of-smelt).

```mermaid
flowchart LR
    subgraph laptop
        T[smelt UI + UI Lua]
        G[another app]
    end
    subgraph dev VM
        S[session + session Lua] --> D[(store)]
    end
    T <-->|ssh, stdio| S
    G <-->|client library| S
    E[editor] <-->|ACP adapter| S
```

## The feed

A client follows a session with one subscription. The answer is
a stream of **updates**. There is one kind of message, and a snapshot is only an
update that starts from nothing.

```json
{
  "cursor": "k3f9…:41:1207",
  "reset": false,
  "parts": { "queue": [] },
  "transcript": {
    "records": 812,
    "changes": [
      { "op": "append", "id": 812, "path": "/block/Text/content", "at": 40, "text": "…" }
    ]
  }
}
```

- `reset` tells the client to forget everything first.
- `parts` are small documents, each sent whole when it changes: `status`,
  `info`, `work`, `turn`, `queue`, `requests`, `commands` and `signals`, the
  values that plugins share. What a Lua function such as `model.list` returns in the
  session is a part too, so a UI answers it at once.
- `events` tell what happened, such as the end of a turn or a notice. They change
  nothing by themselves. What happened before anyone followed waits for the first one.
- `transcript` changes entries by ID: `insert`, `put`, `append` and `remove`.
- `cursor` names the state after the update. It is opaque.

A client that reconnects passes its last cursor. It gets what changed since, or
a `reset` when the session no longer knows.

### No buffer per client

The session keeps no queue of events for a client. The transcript already logs
which blocks changed at which revision. An update is built from that log and
the **current** contents when the client is ready for one. So:

- A slow client gets fewer, larger updates. It never holds up the session, and
  always ends up with the current state. Of the events it gets the latest 64.
- A dropped connection costs nothing. The same cursor works on a new one.
- Memory is bounded by the log, whatever the number of clients.

### Entries

An entry has an ID that never changes, its kind, and its contents in the form
that the store saves. That form already has to stay readable across versions, so
the feed adds no second one. Text grows with `append`, so a long answer is not
sent again for each word.

A `reset` carries the latest entries. A client asks for others by page: those before or
after the ones it has, or those around a place, which it then has instead. So what it has
always follows each other, and it can hold any part of a long transcript. The
terminal UI gets the page before the ones it has as the view gets near it. A jump to the
start or to a search match far back gets the page around it, and the keys typed meanwhile
wait for that. It keeps about 1 MiB of entries, and forgets those furthest from the view.

The session searches its whole transcript for a client, in the background, and answers with
an entry that may show the text. Only the client knows what it shows of an entry, so it
looks at that one itself and searches on if the text is not there.

Time that passes is no change. A tool call or an agent tells when it started, and each
UI runs its own clock from there.

A client can also watch the transcript of one agent that works for the session. It
arrives in the same updates, with a cursor of its own. A saved session that nobody runs
has no feed: its preview reads the same pages from the store, and applies them the same way.

## Requests

Everything a client can ask is an `Operation`, and what a user does in a UI is an
`Action`, which has the authority of the person in front of it. A client asks, the
session decides, and the result shows in the feed of every client.

- What a UI's user does travels on the connection that shows the session, so it arrives
  in the order it was done. When the session starts over, the connection goes on with the
  next one, and so does a message typed meanwhile.
- An action carries a key, so a retry after a lost connection does it once and gets the
  same answer. A restart hands the answers over. What comes after the session was saved
  for its end stays unanswered, and the UI sends it again to the process that goes on.
  After a crash nothing is sent again: a message without an answer returns to the prompt.
- An answer comes after an update that shows what the request did, so a UI never has to
  guess. Until then it shows its own request, in one list that the updates clear. A
  message or command shows as sending, behind the queue. The session alone decides whether
  it starts, steers, waits or runs a command.
- Input that a cancelled turn gives back returns to the UI that sent it.
- The first answer to a request wins. It leaves `requests`, which closes the
  dialog in every UI.
- Questions are data: a name, the fields to show and the choices. A UI that has
  a custom dialog of that name draws it. Any other draws a plain one.

Every tool, question and approval has to make sense as plain data. Anything that
only Lua could show is a bug.

## Lua

Both sides read the same config, each from its own machine, in its own Lua VM.
**Every function has one home**:

| Home    | Examples                                                                   | On the other side                 |
| ------- | -------------------------------------------------------------------------- | --------------------------------- |
| session | `tools.register`, `permissions`, `hooks`, `provider`                       | the registration is ignored       |
| UI      | `keymap`, `theme`, `statusline`, `transcript.register_tool`, `ui.*`        | the registration is ignored       |
| both    | commands, events, signals, timers, `settings`, plain Lua                   | each side has its own             |

The VM of a session has no UI code: the modules of a UI are there by name, so that a
config loads, and do nothing. In a UI, the same goes for what only acts for the agent.

Plain Lua variables exist once per side, and a handler for an event runs on both.
A plugin that acts for the agent does so where `smelt.frontend.runs_session()`,
and one that acts for the person where `smelt.frontend.shows_ui()`. A value that
both sides need is a **signal of the session** (`home = "session"`), which the
session writes and every UI reads.

A UI calls what belongs to the session with the same function, which then asks the
session. Each function declares its home where it is registered: `.at(Home::Session)` in
Rust, `internal.remote.home(path, "session")` in Lua. One without a home runs where it is
called, and a test fails for a Lua function without one beside functions that cross.
`bootstrap/remote.lua` then replaces the ones that cross. Which ones do is settled when a
UI loads, so one that goes to a session on another machine starts again there.

UI code that touches files, Git or processes acts on the session's machine, and
`smelt.here` on its own. A program in a window runs over there too, through an `ssh` of
its own. What else keeps something open, such as a watched file, cannot cross. For a
session on another machine it fails and points to `smelt.here`, so nothing acts on the
wrong files. Links, the clipboard and notifications are the UI's.

Only data crosses. Lua code never does. A function that a UI passes along stays in the
UI: the session sends back what it is called with. When the UI's task ends, so does the
call in the session. A Git diff crosses as its patches and is indexed again where it is
shown. Text from a session is untrusted to the UI and is stripped of terminal controls.

## Changing things while they run

| What changes      | When it takes effect                                                         |
| ----------------- | ---------------------------------------------------------------------------- |
| UI config         | When saved, also during a turn.                                              |
| Session config    | After the turn, or before its next model request with `/reload now`.         |
| UI binary         | At any time. The draft is kept.                                              |
| Session binary    | When idle, or between two model requests. The turn goes on in the new one.   |

A config that fails to load leaves the previous one in place. A tool that runs
finishes with the code it started with.

A restart replaces the session process in place. It first waits for the commands,
agents and answers that the turn still needs, so nothing is cut off. The queue is
saved as it changes. After a crash the turn is marked interrupted and the user
decides. No tool runs again by itself. An open question is not saved: it is gone
with the crash, and the model asks again when it continues.

A session on its way out says so (`ending`). Whoever wants to show it again waits
until its process is gone, and then starts the next one.

Client and session may have different versions. Each ignores fields and parts it
does not know, and a client that cannot apply an update asks for a `reset`. One
that is too old to follow at all has to run smelt on that machine, over `ssh -t`.

## Libraries

| Crate              | For                                                                       |
| ------------------ | ------------------------------------------------------------------------- |
| `smelt-protocol`   | The data: updates, entries, and the mirror that applies them.             |
| `smelt-control`    | Hosts and clients: find, start, follow and drive sessions on any machine. |
| `smelt-transcript` | Producing the feed from a transcript, and typed blocks for a UI.          |
| `smelt-viewer`     | What a UI of any kind knows of the session it shows. Draws nothing.       |
| `smelt-lifecycle`  | How a session and a UI alike start, load the user's config and end.       |
| `smelt-harness`    | The session itself. No UI links it.                                       |
| `smelt-tui`        | The terminal UI.                                                          |

[ACP](https://agentclientprotocol.com) is an adapter over the same client
(`src/acp.rs`). It joins a running session like any other client does.

A multiplexer, a desktop app or a gateway for several machines is a separate
program on top of `smelt-control`. smelt addresses sessions on other machines, but
keeps no list of machines, and knows nothing of windows of other programs.
