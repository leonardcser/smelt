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
`smelt.cmd.command_line` or `smelt.win.navigation`
with `:remove()`. Lists and pickers use ordinary buffers, windows and scopes.
The renderer materializes only visible rows and overscan. Session appearance
uses `smelt.theme.set_layer`; Lua chooses which groups a tint patches.

The host owns delivery and safety, not the choice of widget. It supervises
shell jobs, validates image bounds, tracks search targets and guards modal
focus. `smelt.confirm.open` receives a decision handle for one request.
A public event ID cannot resolve it. A broken or missing approval UI denies
the call. See the [built-in views](docs/extend/views.md) for replacement examples.

## Runtime tiers

`Host` functions work in core and headless runtimes. `UiHost` functions need an
active terminal UI and raise `<api> requires an active terminal UI` without one.
Every public name exists in every runtime: `crates/core/src/lua/ui_only_api.txt`
lists the ones a headless runtime lacks, and stand-ins that raise fill them in.
Configuration guards its UI setup with `smelt.frontend.is_interactive()`, never by
testing whether a function exists.

`cargo xtask gen-lua-docs` writes that list and fails when a function documented as
`Host` is missing from a headless runtime.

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

## Conventions

One rule per question, so a plugin author can guess the next function.
`crates/xtask/src/lua_api_lint.rs` checks the ones marked with \* whenever the
docs are generated. Its exceptions need a reason, and an unused one is an error.

### Shape

- Required arguments come first, one by one. Everything optional goes in a last
  `opts` table. A function that takes many required fields takes one `spec`.
- `opts` and `spec` have a documented class\*. smelt rejects unknown fields, wrong
  types and missing required fields. Rust uses `#[derive(LuaOpts)]`; bundled Lua
  declares a `---@class` and calls `__smelt_internal.options("<class>", opts)`.
  The documented type is what is checked, so name the accepted strings or an
  `---@alias` of them.
- Bundled code has no hidden options such as `_input`\*. Make the option public,
  or call the internal function below the public one.
- `x()` reads a value and `set_x(value)` changes it.
- Handles have methods that take `self`\*, called with `:`.
- A function that has to wait yields and returns its result. Callbacks are for
  things that happen more than once. There are no `_async` twins\*.

### Extending

- `register(name, spec)` or `register(spec)` adds something with a name.
  Reusing a name layers over the earlier one, also over a built-in.
- `smelt.extend(point, name, fn)` wraps what smelt does at a point. `fn` gets
  `next`, so extensions compose. The `smelt.ExtensionPoint` alias lists the
  points, and bundled code declares each with `__smelt_internal.extension_point`.
- `register*`, `extend*` and `on` return a `smelt.Reg`\*. Its `:remove()` brings
  back what was there before.
- `get` returns a copy of a definition. Change it and register it again.
- A handle ends with `close` (views and connections), `remove` (registrations and
  resources) or `cancel` (running work).

### Names

- `description`, `style`, `limit`, `cwd`, `handler` and `on_*` are the words for
  those things. `desc`, `callback` and a bare `timeout` or `delay` are not used\*.
- Times carry their unit: `timeout_ms`, `updated_at_ms`\*.
- Items and rows count from 1. Byte offsets and byte columns count from 0. Rust
  counts from 0 and converts with `LuaIndex`.
- Every function and field has a description\*.

## Values and failures

- Buffer text mutations snap stale offsets at UTF-8 boundaries.
- Omitted optional values and explicit `nil` have the same meaning unless a
  setter documents `nil` as a clear, such as `smelt.model.set_preferred`.
- Invalid arguments, unavailable runtime capabilities, and violated preconditions
  raise Lua errors.
- Fallible synchronous and coroutine I/O returns `(value, nil)` on success and
  `(nil, message)` on operational failure, never `(false, message)`\*. An action
  with nothing to return gives `true`. APIs expose an additional status,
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
