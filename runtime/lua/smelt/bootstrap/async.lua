-- Yielding wrappers over host services: session, notebook, image,
-- process, git, http, auth and grep. Each yields the calling task until the
-- host resolves the request.

local internal = __smelt_internal
local require_yieldable = internal.require_yieldable

-- Send an auxiliary request and wait for its answer. `send(on_response)`
-- returns its id, or nil and what `answer.err` reports. Cancelling the task
-- cancels the request.
local function await_answer(send)
  local request
  local ok, answer = pcall(smelt.task.external, function(id)
    local err
    request, err = send(function(response, failure)
      smelt.task.resume(id, { response = response, err = failure })
    end)
    if not request then smelt.task.resume(id, { err = err }) end
  end)
  if not ok then
    if request then internal.engine.__cancel_ask(request) end
    error(answer, 0)
  end
  return answer.response, answer.err
end

local function unsent(message) return { kind = "other", message = message } end

--- Run an out-of-band LLM request without touching the main turn, and wait for
--- its answer. `spec.system` sets the system prompt; `spec.inherit = true`
--- instead reuses the session's system prompt, tools, reasoning effort and,
--- without `spec.messages`, its model-visible history. Must run in a yieldable
--- task; cancelling the task cancels the request. Raises on an invalid spec.
---@tier host
---@type fun(spec: smelt.engine.AskSpec): smelt.engine.AskResponse?, smelt.engine.AskError?
function smelt.engine.ask(spec)
  require_yieldable("smelt.engine.ask")
  return await_answer(function(on_response)
    local id, err = internal.engine.__ask(spec, on_response)
    return id, unsent(err)
  end)
end

--- Summarize the older part of a conversation so it fits its model again,
--- keeping the most recent exchanges word for word. The request inherits the
--- session's system prompt, tools and reasoning effort, sharing the main turn's
--- prompt cache; the model may not call tools, and empty answers are retried.
--- Returns nil when nothing is old enough to summarize. Must run in a yieldable
--- task; cancelling the task cancels the request.
---@tier host
---@type fun(spec: smelt.engine.CompactSpec): smelt.engine.Summary?, smelt.engine.AskError?
function smelt.engine.compact(spec)
  require_yieldable("smelt.engine.compact")
  local first_kept
  local response, err = await_answer(function(on_response)
    local id, first, message = internal.engine.__compact(spec, on_response)
    first_kept = first
    return id, message and unsent(message)
  end)
  if not response then return nil, err end
  return { content = response.content, first_kept = first_kept }
end

--- A conversation summary from `smelt.engine.compact`.
---@class smelt.engine.Summary
---@field content string The summary, which replaces the messages before `first_kept`.
---@field first_kept integer Index of the first message kept word for word.

---@class smelt.text.Prediction
---@field suffix string Text to append to the draft.
---@field confidence number Estimated probability from 0 to 1.

---@class smelt.text.WordModel
---@field observe fun(self: smelt.text.WordModel, text: string) Learn prose from one sample, without prompt history filters.
---@field complete fun(self: smelt.text.WordModel, text: string): smelt.text.Prediction? Predict from observed words using the supplied text as context. Does not train the model.

---@class smelt.text.Reference
---@field kind smelt.text.ReferenceKind Bare filenames and domains share `name`.
---@field text string Recognized spelling, including any file location.
---@field start_byte integer Zero-based byte offset in the source field.
---@field end_byte integer Exclusive byte end. For a reference-style link the range covers its use site.
---@field inline_code boolean Whether the reference occurred inside inline Markdown code.
---@field path? string File path without a location suffix. May not exist.
---@field line? integer First line of a file location.
---@field column? integer File location column.
---@field host? string Host of an HTTP(S) link.
---@field has_query? boolean HTTP(S) URL includes a query string.
---@field has_fragment? boolean HTTP(S) URL includes a fragment.
---@field source? smelt.transcript.ReferenceSource Transcript field, absent for standalone text.
---@field tool? string Tool name for a tool field.

--- A live session as `smelt.peers.list` returns it.
---@class smelt.peers.Peer
---@field id string Session ID, as `smelt.peers.message` takes it.
---@field title? string Session title, once it has one.
---@field cwd string Working directory.
---@field branch string Empty outside Git.
---@field state "idle"|"busy"|"waiting"|"completed"|"needs_attention" What the session is doing.
---@field control boolean The session also accepts local control.
---@field same_project boolean It works in this session's repository, including linked worktrees, or in the same directory outside Git.

--- List the live sessions that accept messages, including this one. Unix only.
--- Call from a tool or `smelt.spawn`.
---@type fun(): smelt.peers.Peer[]?, string?
function smelt.peers.list()
  return internal.await("smelt.peers.list", internal.peers.__list)
end

--- Send the session `id` a message of up to 4096 bytes from the agent `from`,
--- usually this session's ID. Its model reads the message in the running turn
--- or starts one. Returns `true` once the message is queued, or `nil, err`: a
--- session takes at most eight messages a minute. Call from a tool or
--- `smelt.spawn`.
---@type fun(id: string, from: string, text: string): boolean?, string?
function smelt.peers.message(id, from, text)
  return internal.await("smelt.peers.message", internal.peers.__message, id, from, text)
end

if smelt.transcript then
  --- Return references from completed transcript blocks, newest blocks first.
  --- `sources` defaults to `{ 'assistant' }`; also accepts `user`, `tool_summary`,
  --- `tool_argument` (path and URL fields only), `tool_output`, `exec` and `delivery`.
  --- `per_source` limits recent messages or blocks per source. Filter by `kinds`.
  --- Scans the last 32 records, up to 12,000 bytes and 128 matches per field,
  --- with a 1 MiB budget for unloaded records. `limit` defaults to 256 (max 1024).
  --- Runs off the UI thread. Call from a yieldable task. Returns nil, err on read failure.
  ---@tier ui_host
  ---@type fun(opts?: smelt.transcript.ReferenceOpts): smelt.text.Reference[]?, string?
  function smelt.transcript.references(opts)
    return internal.await("smelt.transcript.references", internal.transcript.__references, opts)
  end

  local function loaded(name, request)
    require_yieldable(name)
    local result = smelt.task.external(function(id)
      request(function(value) smelt.task.resume(id, { value = value }) end)
    end)
    if result.value == nil then return nil, "another session replaced the transcript" end
    return result.value, nil
  end

  --- Return the display text of the loaded transcript window, newline-joined,
  --- once the next frame has loaded it. Lays out every loaded block: prefer
  --- `rows(first, last)` for bounded reads. Must run in a yieldable task.
  --- Returns `nil, err` when the session changes first.
  ---@tier ui_host
  ---@type fun(): string?, string?
  function smelt.transcript.loaded_text()
    return loaded("smelt.transcript.loaded_text", internal.transcript.__request_loaded_text)
  end

  --- Return the blocks of the loaded transcript window as `{ record_index,
  --- block_id, role, first_row, rows, first_line, streaming }`, once the next
  --- frame has loaded it. Lays out every loaded block: prefer
  --- `visible_blocks()`. `record_index` is the block's position in the whole
  --- transcript but not a navigation handle; use committed view targets with
  --- `reveal`. Must run in a yieldable task. Returns `nil, err` when the
  --- session changes first.
  ---@tier ui_host
  ---@type fun(): table[]?, string?
  function smelt.transcript.loaded_blocks()
    return loaded("smelt.transcript.loaded_blocks", internal.transcript.__request_loaded_blocks)
  end
end

if smelt.prompt then
  --- Return distinct single-line prompts that extend `prefix`, most frequent
  --- first, then newest. Match ignoring ASCII case and runs of whitespace.
  --- A trailing space requires a word boundary. Blank prefixes return no
  --- results. Return the latest original text of each continuation.
  --- Indexing and lookup run off the UI thread. Must run in a yieldable task.
  ---@tier ui_host
  ---@type fun(prefix: string, opts?: smelt.prompt.history.ContinuationOpts): string[]
  function smelt.prompt.history.continuations(prefix, opts)
    local rows = internal.await(
      "smelt.prompt.history.continuations",
      internal.prompt.history.__continuations,
      prefix,
      opts
    )
    return rows
  end

  --- Predict a suffix from local prompt history and the current draft.
  --- Skips commands and prompts over 4000 bytes for training and prediction.
  --- Returns nil for no match. Confidence ranges from 0 to 1.
  --- Runs off the UI thread. Call from a yieldable task.
  ---@tier ui_host
  ---@type fun(text: string): smelt.text.Prediction?
  function smelt.prompt.history.complete(text)
    local prediction = internal.await(
      "smelt.prompt.history.complete",
      internal.prompt.history.__complete,
      text
    )
    return prediction
  end
end

if smelt.session then
  --- Queue literal text as a user turn and wait for that turn's result.
  --- No slash commands, shell escapes or file expansion. `text` is nil if
  --- the assistant returned no text. Returns nil, message on failure, plus
  --- { turn, kind?, retry_at_ms? } if the turn started. Cancellation has
  --- kind "cancelled". Retry times are Unix milliseconds.
  --- Use in a yielding command or spawned task in a terminal or persistent
  --- headless session, not a tool. Cancelling the wait doesn't cancel the turn.
  ---@tier host
  ---@type fun(text: string): { turn: integer, text: string? }?, string?, { turn: integer, kind: string?, retry_at_ms: integer? }?
  function smelt.session.submit(text)
    require_yieldable("smelt.session.submit")
    if type(text) ~= "string" or not text:find("%S") then return nil, "expected nonblank text" end
    return internal.await("smelt.session.submit", internal.session.__submit, text)
  end

  --- Ask a private question against the current model context. Uses tokens
  --- but runs no tools and adds nothing to history. Call from a yielding task.
  --- Returns the answer or nil, err.
  ---@tier host
  ---@type fun(question: string): string?, string?
  function smelt.session.ask(question)
    require_yieldable("smelt.session.ask")
    if type(question) ~= "string" or not question:find("%S") then return nil, "expected nonblank text" end
    return internal.await("smelt.session.ask", internal.session.__ask, question)
  end

  -- Read session history rows off the UI thread. Returns the rows, or nil and
  -- an error when stored history cannot be read.
  local function read_history(name, prepare, opts)
    require_yieldable(name)
    local result = prepare(opts)
    if type(result) ~= "table" then return internal.await(name, internal.session.__history, result) end
    if result.err then return nil, result.err end
    return result.rows, nil
  end

  --- Return transcript messages as `{ role, content?, reasoning_content?,
  --- tool_calls?, tool_call_id?, is_error? }` rows, oldest first, without
  --- hidden context notes. Reads the whole history off the UI thread;
  --- `opts.limit` returns only the last `limit` messages, found within the
  --- newest 1 MiB of history. Must run in a yieldable task. Returns
  --- `nil, err` when stored history cannot be read. Use
  --- `smelt.session.model_messages()` for the model-visible history after a
  --- checkpoint.
  ---@tier ui_host
  ---@type fun(opts?: smelt.session.HistoryOpts): table[]?, string?
  function smelt.session.messages(opts)
    return read_history("smelt.session.messages", internal.session.__prepare_messages, opts)
  end

  --- Return user and assistant text from semantic history, excluding system
  --- messages, internal notes, and tool results. Rows are
  --- `{ role = 'user'|'assistant', content }`, oldest first. Reads the whole
  --- history off the UI thread; `opts.limit` returns only the last `limit`
  --- rows, found within the newest 1 MiB of history. Must run in a yieldable
  --- task. Returns `nil, err` when stored history cannot be read. Intended
  --- for lightweight auxiliary prompts such as input prediction.
  ---@tier ui_host
  ---@type fun(opts?: smelt.session.HistoryOpts): table[]?, string?
  function smelt.session.conversation(opts)
    return read_history("smelt.session.conversation", internal.session.__prepare_conversation, opts)
  end

  --- Read a page of rewindable user turns off the UI thread, newest page
  --- first and each page in chronological order. Uses the transcript index
  --- without decoding assistant output. Returns `{ turns, next_before? }`,
  --- where each turn is `{ history_index, label }`: `history_index` is what
  --- `rewind_to` takes and `label` the first line of the user message. Pass `next_before` to read older turns. Must run in a
  --- yieldable task. Returns `nil, err` when stored turns cannot be read.
  ---@see smelt.session.rewind_to
  ---@tier ui_host
  ---@type fun(before?: integer): { turns: table[], next_before: integer? }?, string?
  function smelt.session.turns(before)
    require_yieldable("smelt.session.turns")
    local request = internal.session.__prepare_turns(before)
    if type(request) == "table" then return request, nil end
    return internal.await("smelt.session.turns", internal.session.__turns, request)
  end

  --- Save a copy of the current session as a new one, and stay in this one.
  --- Without any history yet, the new session holds `opts.messages` alone. A
  --- running turn goes on, and the copy holds the steps it has finished. Must run in a
  --- yieldable task. Returns the id of the new session once it is saved, or
  --- `nil, err`, such as in an ephemeral session.
  ---@see smelt.sessions.load
  ---@tier ui_host
  ---@type fun(opts?: smelt.session.ForkAsideOpts): string?, string?
  function smelt.session.fork_aside(opts)
    require_yieldable("smelt.session.fork_aside")
    local result = smelt.task.external(function(id) internal.session.__start_fork_aside(id, opts) end)
    return result.id, result.err
  end
end

if smelt.sessions then
  --- List saved sessions other than the current one, newest first, reading
  --- the store off the UI thread. Must run in a yieldable task. Rows are
  --- `{ id, title?, slug?, subtitle?, cwd?, project?, worktree?, gone,
  --- parent_id?, updated_at_ms, created_at_ms, size_bytes? }`;
  --- `subtitle` is the start of the first user message. `project` is
  --- `{ name, root, current }`: the repository's main checkout the session
  --- ran in (the directory itself outside Git), and whether it is the
  --- current working directory's project. `worktree` names the linked
  --- worktree the session ran in. `gone` is true once that directory, or
  --- that worktree, no longer exists.
  --- Returns `nil, err` when the store cannot be read.
  ---@tier ui_host
  ---@type fun(): table[]?, string?
  function smelt.sessions.list()
    return internal.await("smelt.sessions.list", internal.sessions.__list)
  end

  --- One matching saved session.
  ---@class smelt.sessions.SearchMatch
  ---@field id string Saved session ID.
  ---@field history_index integer Latest matching history item, for `smelt.sessions.render_preview`.
  ---@field user_match boolean Whether any user prompt matched, even if the latest hit was a reply.

  --- Find saved sessions whose conversation text (`smelt.sessions.text`)
  --- contains `query`, ignoring case, using the full-text index off the UI
  --- thread. Must run in a yieldable task. Returns one match per session
  --- in no particular order; queries shorter than three characters match
  --- nothing. Returns `nil, err` when the index cannot be read.
  ---@tier ui_host
  ---@type fun(query: string): smelt.sessions.SearchMatch[]?, string?
  function smelt.sessions.search(query)
    return internal.await("smelt.sessions.search", internal.sessions.__search, query)
  end
end

if smelt.worktree then
  --- Create or open a managed git worktree off the UI thread, then request a
  --- coherent cwd transition. Must run in a yieldable task. New worktrees go
  --- in `dir()`. Returns `{ name, branch, path, base, created }`, or
  --- `nil, err`. The cwd, Lua project config, prompt inputs, permissions,
  --- and watcher roots commit together. Sequential tool results wait for
  --- the commit; concurrent cwd-changing model tools are rejected. Other
  --- callers commit at an idle safe point.
  ---@see smelt.worktree.dir
  ---@tier ui_host
  ---@type fun(opts: smelt.worktree.EnterOpts): { name: string, branch: string, path: string, base: string, created: boolean }?, string?
  function smelt.worktree.enter(opts)
    local entered, err = internal.await("smelt.worktree.enter", internal.worktree.__enter, opts)
    if not entered then return nil, err end
    local switched, switch_err = smelt.session.switch_cwd(entered.path)
    if not switched then return nil, switch_err end
    return entered, nil
  end

  --- List managed worktrees off the UI thread, sorted by name. Must run in a
  --- yieldable task. Rows are `{ name, branch, path, base, current }`.
  --- Returns `nil, err` when git cannot list them.
  ---@tier ui_host
  ---@type fun(): { name: string, branch: string, path: string, base: string, current: boolean }[]?, string?
  function smelt.worktree.list()
    return internal.await("smelt.worktree.list", internal.worktree.__list)
  end
end

--- Read and base64-encode a file as a `data:` URL off the main thread. Without
--- `mime`, the MIME type is sniffed from the image bytes, falling back to the
--- file extension. Returns `nil, err` when the file cannot be read.
---@type fun(path: string, mime?: string): string?, string?
function smelt.image.read_as_data_url(path, mime)
  return internal.await("smelt.image.read_as_data_url", internal.image.__read_as_data_url, path, mime)
end

--- Decode an image off the main thread into a small display copy for
--- `smelt.layout.image`. Returns `{ data, original, width, height }` with the
--- source dimensions, or `nil, err` when the file cannot be read or decoded.
--- `original` holds the whole file when `data` has a lower resolution and the
--- file is at most 8 MB. Return it as the `original` display field of a tool
--- beside `image`, and the image viewer shows it.
---@type fun(path: string): { data: string, original: string?, width: integer, height: integer }?, string?
function smelt.image.display_snapshot(path)
  return internal.await("smelt.image.display_snapshot", internal.image.__display_snapshot, path)
end

-- Apply a notebook edit (cell insert/replace/delete) described by `args` off
-- the main thread and persist the new file under the per-path advisory lock.
-- Returns `{ message, metadata }` or `nil, err`. `expected_revision` rejects
-- the write if the notebook changed after preparation.
function internal.notebook.apply_edit(args, expected_revision)
  return internal.await("notebook.apply_edit", internal.notebook.__apply_edit, args or {}, expected_revision)
end

--- Spawn `command` as a contained background shell job. Yields while smelt
--- selects and verifies the containment backend, then returns an opaque job ID.
--- Inside a tool call the job runs in the call's sandbox (see
--- `smelt.sandbox`). Must run in a yieldable task.
---@type fun(command: string, opts?: smelt.process.SpawnBgOpts): string
function smelt.process.spawn_bg(command, opts)
  local id, err = internal.await("smelt.process.spawn_bg", internal.process.__spawn_bg, command, opts)
  if err ~= nil then error(err, 2) end
  return id
end

--- Run `cmd` with `args` off the main thread and wait until it exits. Must run
--- in a yieldable task. Inside a tool call the child runs in the call's
--- sandbox (see `smelt.sandbox`). Returns `nil, err` when it cannot start.
--- Cancelling the task (e.g. by `smelt.task.timeout` or `:remove()` on the
--- parent spawn) kills the child's process group and raises
--- `{ kind = "cancelled" }`, like every other yielding function.
---@type fun(cmd: string, args?: string[], opts?: smelt.process.RunOpts): { stdout: string, stderr: string, exit_code: integer, timed_out: boolean }?, string?
function smelt.process.run(cmd, args, opts)
  return internal.await("smelt.process.run", internal.process.__run, cmd, args, opts)
end

--- A child process started by `smelt.process.spawn`. It is also a `Reg`.
---@class smelt.process.Process
---@field pid fun(self: smelt.process.Process): integer? The process id, when the OS reports one.
---@field write fun(self: smelt.process.Process, data: string): true?, string? Queue `data` for stdin without blocking. Returns `nil, err` if stdin is closed or its queue is full. A rejected write queues no bytes.
---@field close_stdin fun(self: smelt.process.Process) Close stdin once the queued data is written.
---@field kill fun(self: smelt.process.Process) SIGTERM its process group, then SIGKILL it after 2 s. `on_exit` follows.
---@field remove fun(self: smelt.process.Process): boolean Kill the process and stop calling its handlers. True the first time.

local Process = {}
Process.__index = Process

function Process:pid() return self._pid end

function Process:write(data)
  if type(data) ~= "string" then error("smelt.process.Process:write: data must be a string", 2) end
  return internal.process.__child_write(self._id, data)
end

function Process:close_stdin() internal.process.__child_close_stdin(self._id) end

function Process:kill() internal.process.__child_kill(self._id) end

function Process:remove() return self._reg:remove() end

--- Start `cmd` with `args` as a long-lived child with pipes, for servers
--- that talk over stdin and stdout. Unlike `smelt.process.run`, it returns
--- at once and does not yield. The child runs in its own process group and
--- belongs to the Lua generation that started it: `/reload`, shutdown and
--- `:remove()` kill it. Handlers run in one task, in the order the events
--- happen; a handler that yields delays the next events. Returns `(process, nil)`, or `(nil, err)` when it
--- cannot start.
---@type fun(cmd: string, args?: string[], opts?: smelt.process.SpawnOpts): smelt.process.Process?, string?
function smelt.process.spawn(cmd, args, opts)
  opts = opts or {}
  local id, pid, err = internal.process.__child_spawn(cmd, args, opts)
  if not id then return nil, err end
  local handlers = { stdout = opts.on_stdout, stderr = opts.on_stderr, exit = opts.on_exit }
  local reader = internal.read_stream(
    function(task_id) internal.process.__child_arm(id, task_id) end,
    function(event)
      local handler = handlers[event.kind]
      if event.kind == "exit" then
        internal.process.__child_release(id)
        if handler then handler({ code = event.code, signal = event.signal }) end
      elseif handler then
        handler(event.data)
      end
    end,
    "process.spawn_handler_failed",
    function(event) return { cmd = cmd, event = event.kind } end
  )
  local reg = smelt.reg.compose(
    smelt.reg.new(function() internal.process.__child_release(id) end),
    reader
  )
  return setmetatable({ _id = id, _pid = pid, _reg = reg }, Process), nil
end

--- Load separate unstaged (index to worktree) and staged (HEAD to index) changes
--- without passing patch bodies through Lua. Yields inside `smelt.spawn`; cancellation terminates Git. `cwd`
--- defaults to the runtime workspace and `context` to 3. The snapshot is stable
--- until explicitly refreshed; a clean repository returns an empty diff.
--- A working snapshot also reports, from the same `git status`, the checked-out
--- branch (nil when detached), the `HEAD` commit (nil before the first commit),
--- its upstream such as `origin/main`, the full `ahead`/`behind` counts, and
--- the rebase, merge, cherry-pick, revert or bisect `operation` in progress.
--- Its file tree lists up to 50 unpushed and 50 unpulled commits. Reads local refs only; no fetch runs.
--- With `revision`, load a read-only first-parent commit patch. With `base` too,
--- compare the merge base of base/revision to revision. Revisions resolve to immutable IDs.
--- `paths` limits the snapshot to Git pathspecs relative to `cwd`, such as
--- `src` or `*.rs`.
--- With `patches = false`, only list the changed files of the working tree,
--- which is faster: no changed lines, line totals or commit lists, and a renamed
--- file shows as a deleted and a new one.
---@type fun(opts?: smelt.git.DiffOpts): smelt.git.Snapshot?, string?
function smelt.git.diff(opts)
  return internal.await("smelt.git.diff", internal.git.__diff, opts or {})
end

--- Read the repository that contains `cwd` (default: the runtime workspace):
--- its root, branch, upstream, remotes with browser URLs, and default branch.
--- Yields inside `smelt.spawn`. Reads local refs and config only; no fetch
--- runs. Returns `nil, err` outside a Git repository.
---@type fun(opts?: smelt.git.RepoOpts): smelt.git.Repo?, string?
function smelt.git.repo(opts)
  return internal.await("smelt.git.repo", internal.git.__repo, opts or {})
end

--- Load up to 50 commits, including merge commits.
--- `branch` restricts history to base..HEAD; base defaults to main, then master.
--- Pass returned `head`, `base_id` as `base`, and an accumulated `skip` for stable pagination.
--- `more` indicates another page. No network operations are performed.
--- `paths` keeps only commits that touch those pathspecs, relative to `cwd`.
---@type fun(opts?: smelt.git.HistoryOpts): { commits: smelt.git.Commit[], base: string?, base_id: string?, head: string?, more: boolean }?, string?
function smelt.git.history(opts)
  return internal.await("smelt.git.history", internal.git.__history, opts or {})
end

-- Apply `action` to the files or rows `sel` picks from `diff`, off the UI
-- thread, and return its outcome.
local function change(name, diff, sel, action)
  require_yieldable(name)
  if type(sel) ~= "table" or (sel.files == nil) == (sel.rows == nil) then
    error(name .. ": sel must be { files = { first, last? } } or { rows = { first, last? } }", 3)
  end
  local range = sel.files or sel.rows
  local first, last = range[1], range[2] or range[1]
  local start = sel.files and internal.git.__change or internal.git.__change_hunks
  return internal.await(name, start, diff, first, last, action)
end

--- Stage, unstage, or toggle part of a Git snapshot. `sel` picks either
--- files, `{ files = { first, last? } }`, or the hunks of document rows,
--- `{ rows = { first, last? } }`; both are 1-based inclusive ranges within
--- one section. Toggle stages unstaged entries and unstages staged entries.
--- A row in a hunk, a change with the context the document first shows
--- around it, selects the hunk, even after folds are expanded; a file header
--- row selects the whole file; other unchanged rows select nothing. Modified
--- text files change in one `git apply`, which fails without changes when
--- the index moved on; new, deleted, renamed, binary and unmerged files
--- change only as a whole. Updates the real index, never worktree contents,
--- off the UI thread. Yields inside `smelt.spawn`. Returns `true`, or
--- `nil, error` when the change did not report success or `sel` selects no
--- change; a cancellation or timeout may need a refresh to verify the
--- repository state. Snapshots never change: load a fresh one with
--- `smelt.git.diff` to show the result.
---@type fun(diff: smelt.diff.Diff, sel: { files: integer[]?, rows: integer[]? }, action: "stage"|"unstage"|"toggle"): true?, string?
function smelt.git.stage(diff, sel, action)
  return change("smelt.git.stage", diff, sel, action)
end

--- Throw away the unstaged changes `sel` picks from a Git snapshot, chosen
--- as `smelt.git.stage` chooses them, all in the unstaged section: tracked
--- files return to their staged content and new files, untracked or added
--- with `git add -N`, are deleted. Staged changes stay. Returns like
--- `smelt.git.stage`.
---@type fun(diff: smelt.diff.Diff, sel: { files: integer[]?, rows: integer[]? }): true?, string?
function smelt.git.discard(diff, sel)
  return change("smelt.git.discard", diff, sel, "discard")
end

--- Line totals of commits against their first parent, keyed by full commit ID:
--- `{ [id] = { additions, deletions, binary } }`. Git diffs every listed commit,
--- so load a history page first and its totals after. `commits` are full or
--- abbreviated hexadecimal IDs; revision syntax is rejected. `paths` counts
--- only lines within those pathspecs, relative to `cwd`.
---@type fun(opts: smelt.git.StatsOpts): table<string, smelt.diff.Totals>?, string?
function smelt.git.stats(opts)
  return internal.await("smelt.git.stats", internal.git.__stats, opts)
end

--- Perform an HTTP GET against `url`. Must run in a yieldable task; cancelling
--- it drops the request and raises `{ kind = "cancelled" }`. `truncated`
--- reports that the body limit was reached. A non-UTF-8 body is base64 encoded
--- in `body` and reported by `body_encoding = "base64"`.
---@type fun(url: string, opts?: smelt.http.RequestOpts): { status: integer, final_url: string, body: string, body_encoding: string?, headers: table, truncated: boolean }?, string?
function smelt.http.get(url, opts)
  return internal.await("smelt.http.get", internal.http.__get, url, opts)
end

--- Perform an HTTP POST against `url` with `body` bytes. Same return shape as `smelt.http.get`.
---@type fun(url: string, body?: string, opts?: smelt.http.RequestOpts): { status: integer, final_url: string, body: string, body_encoding: string?, headers: table, truncated: boolean }?, string?
function smelt.http.post(url, body, opts)
  return internal.await("smelt.http.post", internal.http.__post, url, body, opts)
end

--- Run an authenticated request against a provider-owned endpoint using
--- smelt-managed credentials. Credentials stay in Rust; Lua receives only
--- the HTTP status and body.
---@type fun(provider: string, opts: smelt.auth.RequestOpts): { status: integer, body: string }?, string?
function smelt.auth.request(provider, opts)
  return internal.await("smelt.auth.request", internal.auth.__request, provider, opts)
end

--- Fetch parsed managed-provider usage. Credentials stay in Rust; Lua receives
--- provider-neutral rows with `{ label, used, limit, reset_at_ms? }`.
--- Times are Unix milliseconds, formatted by the consumer.
--- Supported for `codex`, `kimi-code`, and `claude-code` (asks the installed
--- Claude Code without a model request). Codex also reports plan and credits.
--- Codex and Claude Code report `reset_credits` as `{ count, inventory?, options? }`:
--- `inventory` holds `{ expires_at_ms? }` entries, and Claude Code lists the reset
--- kinds to choose from as `options` of `{ id, label, refills, description, count, expires_at_ms? }`.
---@type fun(provider: string): { summary: table?, limits: table[], plan: string?, credits: string?, reset_credits: table? }?, string?
function smelt.auth.managed_usage(provider)
  return internal.await("smelt.auth.managed_usage", internal.auth.__managed_usage, provider)
end

--- Redeem one usage limit reset credit of `provider` (`codex` or `claude-code`)
--- using credentials matching `opts.scope`. Returns the provider's message, or
--- `nil, err`.
---@type fun(provider: string, opts: smelt.auth.RedeemOpts): string?, string?
function smelt.auth.redeem_usage_reset(provider, opts)
  return internal.await("smelt.auth.redeem_usage_reset", internal.auth.__redeem_usage_reset, provider, opts)
end
