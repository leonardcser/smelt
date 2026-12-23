# Lua API Boundary

This document defines the alpha Lua boundary behind `smelt.api_version == "1"`.
Rust declarations and bundled Lua annotations generate the reference docs,
LuaCATS stubs, and completion data. They describe the current API, not a frozen
compatibility inventory.

## Visibility

- **Public** APIs are available to plugins and configuration. High-level helpers
  and low-level primitives share the same documentation and compatibility policy.
- **Internal** is bundled-runtime machinery. Rust stores these capabilities in a
  VM-private registry tree, and only trusted bundled Lua chunks receive the
  private `__smelt_internal` reference. User and project configuration, plugins,
  runtime overrides, `require`, and `package.loaded` cannot obtain it.

## Capability map

| Plugin capability                 | Public API                                                                                     | Bundled use case                                         | Lower-level options                                                                |
| --------------------------------- | ---------------------------------------------------------------------------------------------- | -------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| Commands and input actions        | `smelt.cmd`, `smelt.keymap`, `smelt.events`                                                    | command modules and `plugins/esc_chord.lua`              | direct window key/event methods                                                    |
| State and reload-safe work        | `smelt.state`, `smelt.reg`, `smelt.timer`, `smelt.signal`                                      | model preferences, title, prediction, and status refresh | direct signal construction and low-level timers                                    |
| Async I/O and cancellation        | `smelt.spawn`, `smelt.task`, `smelt.fs`, `smelt.http`, `smelt.process`                         | LSP startup, compact requests, and filesystem tools      | raw task and process control where documented                                      |
| Providers, tools, and permissions | `smelt.provider`, `smelt.tools`, `smelt.permissions`, `smelt.engine` hooks                     | compaction and bundled edit/write/notebook tools         | provider middleware and low-level tool registration                                |
| Composable terminal UI            | `smelt.dialog`, `smelt.input`, `smelt.list`, `smelt.picker`, `smelt.ui`                        | confirm, picker, completer, and inspect UI               | `smelt.buf`, `smelt.win`, `smelt.overlay`, `smelt.paint`, and `smelt.confirm.open` |
| Programs in windows               | `smelt.program.open`                                                                           | none                                                     | `smelt.program.new`                                                                |
| Transcript presentation           | semantic `smelt.transcript` views, targets, renderer extensions, groups, and tool presentation | default transcript renderer and inspect views            | direct buffer/window rendering primitives                                          |
| Session and user configuration    | `smelt.settings`, `smelt.session`, `smelt.model`, `smelt.mode`, `smelt.reasoning`              | bundled mode, title, predict, and compact plugins        | low-level config/runtime status snapshots                                          |

Bundled plugins use the public API whenever external plugins have the same
need. Private capabilities are limited to runtime commit, rollback, scope, and
teardown work that user code must not invoke.

### Replaceable application UI

The bundled controllers use the same primitives as plugins. A replacement
can remove `smelt.notify.toasts`, `smelt.prompt.attachment_preview`,
`smelt.cmd.shell_panel`, `smelt.cmd.command_line` or `smelt.win.navigation`
with `:remove()`. Lists and pickers use ordinary buffers, windows and scopes.
The renderer materializes only visible rows and overscan. Session appearance
uses `smelt.theme.set_layer`; Lua chooses which groups a tint patches.

The host owns delivery and safety, not the choice of widget. It supervises
shell jobs, validates image bounds, tracks search targets and guards modal
focus. `smelt.confirm.open` receives a decision handle for one request.
A public event ID cannot resolve it. A broken or missing approval UI denies
the call. See the [UI guide](docs/extend/ui.md) for replacement examples.

## Runtime tiers

`Host` functions work in core and headless runtimes. `UiHost` functions require
an active terminal UI scope and return a Lua runtime error of the form
`<api> requires an active terminal UI` when it is absent. Startup and candidate
loading receive UiHost access only while the application has actually entered
that scope.

## Candidate evaluation

smelt evaluates a replacement Lua generation before committing it. Declarations
and resources owned by smelt's generation machinery are replaced together on
success; a failed candidate is discarded while the committed generation remains
active.

Operations that directly affect the live application or its environment are
guarded at their Rust or private-runtime effect boundary. Such operations return
an unavailable-during-candidate error until the replacement generation commits.
Pure composition does not need a separate public policy: if it reaches a guarded
effect, that effect rejects the call.

This mechanism is not a Lua sandbox or a general transaction manager. Config and
plugins are trusted in-process code. Arbitrary filesystem, process, network, or
other external effects performed outside smelt-managed declarations are not
rolled back when candidate evaluation fails.

## Values and failures

Public APIs aim to follow these conventions:

- Collections and cursor positions document whether they are 0-based byte
  offsets or 1-based Lua rows/items. Buffer text mutations snap stale offsets at
  UTF-8 boundaries.
- Omitted optional values and explicit `nil` have the same meaning unless a
  setter documents `nil` as a clear, such as `smelt.model.set_preferred`.
- Invalid arguments, unavailable runtime capabilities, and violated preconditions
  raise Lua errors.
- Fallible synchronous and coroutine I/O returns `(value, nil)` on success and
  `(nil, message)` on operational failure. APIs expose an additional status,
  code, or result field when callers need to branch without parsing a message.
  A completed process with a non-zero exit remains a process result, not a host
  failure.
- Tool execution returns `{ content, is_error, metadata? }` because a tool error
  is a model-visible domain result rather than a Lua transport failure.
- Coroutine cancellation raises `{ kind = "cancelled", message }`, the same
  shape a cancelled `smelt.engine.ask` reports. Callers that catch failures
  test `err.kind == "cancelled"` instead of parsing strings.

## Registration and ownership

`smelt.Reg` is the common ownership handle. The first `:remove()` performs
cleanup and returns `true`; later calls are inert and return `false`. A plugin can
combine handles with `smelt.reg.compose` or adapt custom teardown with
`smelt.reg.new`.

Registrations managed by the runtime belong to the Lua generation that created
them. Successful reload rebuilds declarations in a candidate and retires every
registration of the replaced generation. Failed reload discards the
candidate declarations. Shutdown cancels tasks and timers, flushes persistent
state, and removes generation-owned callbacks and resources.

Named UI resources use their documented name as a reuse key. Redeclaration
replaces the existing resource's declared options and keeps its view state;
omission from the next committed generation retires it. Anonymous resources
belong to the generation that created them, so each reload replaces them.
Options a generation sets on built-in windows and the theme it declares last
only for that generation; the next one starts again from the host's own defaults.
Session appearance set through `smelt.theme.set_session` belongs to the host
and shows over every generation's theme.
After removal, registration handles are inert, cancelled tasks cannot publish
results, and stale callbacks are not invoked.

## Alpha version policy

Version 1 is the greenfield alpha API. Breaking alpha cleanup updates the current
declarations and generated artifacts in place. Do not increment the API version
solely to record pre-beta iteration.
