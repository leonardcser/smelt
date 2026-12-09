-- Yielding wrappers over host services: session, notebook, fs, image,
-- process, git, http, auth and grep. Each yields the calling task until the
-- host resolves the request.

local internal = __smelt_internal
local require_yieldable = internal.require_yieldable

local function external_or_err(start)
  local result = smelt.task.external(start)
  if result.err ~= nil then return nil, result.err end
  return result, nil
end

if smelt.session then
  -- Read session history rows off the UI thread. Returns the rows, or nil and
  -- an error when stored history cannot be read.
  local function read_history(name, rows, opts)
    require_yieldable(name)
    local result = internal.session.__prepare_history(rows, opts)
    if type(result) ~= "table" then
      result = smelt.task.external(function(id) internal.session.__start_history(id, result) end)
    end
    if result.err then return nil, result.err end
    return result.rows, nil
  end

  --- Return transcript messages as `{ role, content?, reasoning_content?,
  --- tool_calls?, tool_call_id?, is_error? }` rows, oldest first, without
  --- hidden context notes. Reads the
  --- whole history off the UI thread; `opts.limit` keeps only the last
  --- `limit` messages. `opts.roles` keeps the listed roles and
  --- `opts.include_tool = false` drops tool results, both applied after
  --- `limit`. Must run in a yieldable task. Returns `nil, err` when stored
  --- history cannot be read. Use `smelt.session.model_messages()` for the
  --- model-visible history after a checkpoint.
  ---@tier ui_host
  ---@type fun(opts?: { limit?: integer, roles?: string[], include_tool?: boolean }): table[]?, string?
  function smelt.session.messages(opts)
    return read_history("smelt.session.messages", "messages", opts)
  end

  --- Return user and assistant text from semantic history, excluding system
  --- messages, internal notes, and tool results. Rows are
  --- `{ role = 'user'|'assistant', content }`, oldest first. Reads the whole
  --- history off the UI thread; `opts.limit` keeps only the last `limit`
  --- rows. Must run in a yieldable task. Returns `nil, err` when stored
  --- history cannot be read. Intended for lightweight auxiliary prompts such
  --- as input prediction.
  ---@tier ui_host
  ---@type fun(opts?: { limit?: integer }): table[]?, string?
  function smelt.session.conversation(opts)
    return read_history("smelt.session.conversation", "conversation", opts)
  end

  --- Read a page of rewindable user turns off the UI thread, newest page
  --- first and each page in chronological order. Uses the transcript index
  --- without decoding assistant output. Returns `{ turns, next_before? }`,
  --- where each turn is `{ history_idx, label }`: `history_idx` is the
  --- coordinate `rewind_to` takes and `label` the first line of the user
  --- message. Pass `next_before` to read older turns. Must run in a
  --- yieldable task. Returns `nil, err` when stored turns cannot be read.
  ---@see smelt.session.rewind_to
  ---@tier ui_host
  ---@type fun(before?: integer): { turns: table[], next_before: integer? }?, string?
  function smelt.session.turns(before)
    require_yieldable("smelt.session.turns")
    local request = internal.session.__prepare_turns(before)
    if type(request) == "table" then return request, nil end
    local result = smelt.task.external(function(id) internal.session.__start_turns(id, request) end)
    if result.err then return nil, result.err end
    return result.page, nil
  end

  --- List saved sessions other than the current one, newest first, reading
  --- the store off the UI thread. Must run in a yieldable task. Rows are
  --- `{ id, title?, subtitle?, cwd?, parent_id?, updated_at_ms, created_at_ms,
  --- size_bytes? }`; `subtitle` is the start of the first user message.
  --- Returns `nil, err` when the store cannot be read.
  ---@tier ui_host
  ---@type fun(): table[]?, string?
  function smelt.session.list()
    require_yieldable("smelt.session.list")
    local result = smelt.task.external(function(id) internal.session.__start_list(id) end)
    if result.err then return nil, result.err end
    return result.entries, nil
  end

  --- Find saved sessions whose conversation text (`smelt.session.text`)
  --- contains `query`, ignoring case, using the full-text index off the UI
  --- thread. Must run in a yieldable task. Returns the matching session ids
  --- in no particular order; queries shorter than three characters match
  --- nothing. Returns `nil, err` when the index cannot be read.
  ---@tier ui_host
  ---@type fun(query: string): string[]?, string?
  function smelt.session.search(query)
    require_yieldable("smelt.session.search")
    local result = smelt.task.external(function(id) internal.session.__start_search(id, query) end)
    if result.err then return nil, result.err end
    return result.ids, nil
  end
end

if smelt.worktree then
  --- Create or open a managed git worktree off the UI thread, then request a
  --- coherent cwd transition. Must run in a yieldable task. `opts.name` is
  --- required and is normalized to a safe folder and branch name;
  --- `opts.base` defaults to main, master, or HEAD. New worktrees go in
  --- `dir()`. Returns `{ name, branch, path, base, created, pending }`, or
  --- `nil, err`. The cwd, Lua project config, prompt inputs, permissions,
  --- and watcher roots commit together. Sequential tool results wait for
  --- the commit; concurrent cwd-changing model tools are rejected. Other
  --- callers commit at an idle safe point.
  ---@see smelt.worktree.dir
  ---@tier ui_host
  ---@type fun(opts: { name: string, base?: string }): { name: string, branch: string, path: string, base: string, created: boolean, pending: boolean }?, string?
  function smelt.worktree.enter(opts)
    require_yieldable("smelt.worktree.enter")
    local name = tostring(opts and opts.name or ""):match("^%s*(.-)%s*$")
    if name == "" then return nil, "worktree name is required" end
    local base = tostring(opts.base or ""):match("^%s*(.-)%s*$")
    local result = smelt.task.external(function(id)
      internal.worktree.__start_enter(id, name, base ~= "" and base or nil)
    end)
    if result.err then return nil, result.err end
    local switched, err = smelt.session.switch_cwd(result.path)
    if not switched then return nil, err end
    result.pending = switched.pending
    return result, nil
  end

  --- List managed worktrees off the UI thread, sorted by name. Must run in a
  --- yieldable task. Rows are `{ name, branch, path, base, current }`.
  --- Returns `nil, err` when git cannot list them.
  ---@tier ui_host
  ---@type fun(): { name: string, branch: string, path: string, base: string, current: boolean }[]?, string?
  function smelt.worktree.list()
    require_yieldable("smelt.worktree.list")
    local result = smelt.task.external(function(id) internal.worktree.__start_list(id) end)
    if result.err then return nil, result.err end
    return result.worktrees, nil
  end
end

-- Read `path` off the main thread. Must be called from inside
-- `smelt.spawn(fn)` or a `tool.execute` (anything that runs on the Lua
-- task runtime). Returns `(content, nil)` on success or `(nil, err)` on
-- failure - same convention as `smelt.fs.read`. Third return value is the
-- file mtime in milliseconds when available.
---@type fun(path: string): string?, string?, integer?
function smelt.fs.read_async(path)
  local result = smelt.task.external(function(id) internal.fs.__start_read(id, path) end)
  if result.content ~= nil then return result.content, nil, result.mtime_ms end
  return nil, result.err, nil
end

-- Return `{ is_file, len, mtime_ms }` for `path` off the main thread, or `(nil, err)`.
---@type fun(path: string): table?, string?
function smelt.fs.file_info_async(path)
  return external_or_err(function(id) internal.fs.__start_file_info(id, path) end)
end

-- Write `contents` to `path` off the main thread. Same yielding rules as
-- `smelt.fs.read_async`. Returns `(true, nil, mtime_ms)` on success or
-- `(false, err, nil)` on failure - mirrors `smelt.fs.write`.
---@type fun(path: string, contents: string): boolean, string?, integer?
function smelt.fs.write_async(path, contents)
  local result = smelt.task.external(function(id) internal.fs.__start_write(id, path, contents) end)
  if result.ok then return true, nil, result.mtime_ms end
  return false, result.err, nil
end

-- Create `path` and parents off the main thread. Same return shape as
-- `smelt.fs.mkdir_all`.
---@type fun(path: string): boolean, string?
function smelt.fs.mkdir_all_async(path)
  local result = smelt.task.external(function(id) internal.fs.__start_mkdir_all(id, path) end)
  if result.ok then return true, nil end
  return false, result.err
end

-- Find paths matching `pattern` under `path` off the main thread. `opts`
-- accepts `max`, `max_scanned`, and `timeout_ms`. Returns a table with
-- `{ paths, scanned, truncated, timed_out }` or `(nil, err)`. Inside a tool
-- call, `paths` leaves out the files the call may not read.
---@type fun(pattern: string, path: string?, opts: table?): table?, string?
function smelt.fs.glob_async(pattern, path, opts)
  return external_or_err(function(id) internal.fs.__start_glob(id, pattern, path or "", opts or {}) end)
end

-- Read and base64-encode a file as a `data:` URL off the main thread. Without
-- `mime`, the MIME type is sniffed from the image bytes, falling back to the
-- file extension. Returns `(url, nil)` or `(nil, err)`.
---@type fun(path: string, mime?: string): string?, string?
function smelt.image.read_as_data_url_async(path, mime)
  local result = smelt.task.external(function(id)
    internal.image.__start_read_as_data_url(id, path, mime)
  end)
  if result.url ~= nil then return result.url, nil end
  return nil, result.err
end

-- Decode an image off the main thread into a small display copy for
-- `smelt.layout.image`. Returns `{ data, width, height }` with the source
-- dimensions, or `(nil, err)` when the file cannot be read or decoded.
---@type fun(path: string): { data: string, width: integer, height: integer }?, string?
function smelt.image.display_snapshot_async(path)
  local result = smelt.task.external(function(id)
    internal.image.__start_display_snapshot(id, path)
  end)
  if result.data ~= nil then return result, nil end
  return nil, result.err
end

if smelt.notebook then
  -- Render the Jupyter notebook at `path` off the main thread as cell-by-cell
  -- text starting at `offset` for at most `limit` cells, matching the output
  -- of the built-in `read_file` tool. Returns `(text, nil, raw_json, mtime_ms)`
  -- on success or `(nil, err)` on failure.
  ---@type fun(path: string, offset: integer, limit: integer): string?, string?, string?, integer?
  function smelt.notebook.read_async(path, offset, limit)
    local result = smelt.task.external(function(id)
      internal.notebook.__start_read(id, path, offset, limit)
    end)
    if result.content ~= nil then return result.content, nil, result.raw, result.mtime_ms end
    return nil, result.err, nil, nil
  end

  -- Apply a notebook edit (cell insert/replace/delete) described by `args` off
  -- the main thread and persist the new file under the per-path advisory lock.
  -- Returns `({ message, metadata }, nil)` on success or `(nil, err)`.
  -- `expected_mtime_ms` rejects writes if the notebook changed after preparation.
  ---@type fun(args: table, expected_mtime_ms?: integer): table?, string?
  function smelt.notebook.apply_edit_async(args, expected_mtime_ms)
    local result = smelt.task.external(function(id)
      internal.notebook.__start_apply_edit(id, args or {}, expected_mtime_ms)
    end)
    if result.err ~= nil then return nil, result.err end
    return { message = result.message, metadata = result.metadata }, nil
  end
end

-- Spawn `command` as a contained background shell job. Yields while smelt
-- selects and verifies the containment backend, then returns an opaque job ID.
-- `opts.notify_on_completion` defaults to true. Set false for detached services
-- that should neither keep the session waiting nor start a turn when they exit.
-- Inside a tool call the job runs in the call's sandbox (see
-- `smelt.sandbox`); `opts.sandbox = false` runs it unconfined. Must be
-- called from inside `smelt.spawn(fn)` or a `tool.execute`.
---@type fun(command: string, opts?: { notify_on_completion?: boolean, sandbox?: boolean }): string
function smelt.process.spawn_bg(command, opts)
  local result = smelt.task.external(function(id)
    internal.process.__start_spawn_bg(id, command, opts)
  end)
  if result.err ~= nil then error(result.err, 2) end
  return result.id
end

-- Run `cmd` with `args` off the main thread. Yields the calling
-- coroutine until the child exits; must be called from inside
-- `smelt.spawn(fn)` or a `tool.execute`. `opts` accepts `cwd`, `env`,
-- `timeout_secs`, `stdin`, `max_output_bytes` (default 100 KB, maximum
-- 32 MB) and `sandbox`. Inside a tool call the child runs in the call's
-- sandbox (see `smelt.sandbox`); `sandbox = false` runs it unconfined.
-- Returns `({ stdout, stderr, exit_code, timed_out }, nil)` on success or
-- `(nil, err)` on spawn failure. If the calling coroutine is cancelled
-- (e.g. by `smelt.task.timeout` or by `:remove()` on the parent spawn),
-- the child process is killed (SIGTERM to its process group) and
-- `smelt.task.external` raises `cancelled` - same shape as every other
-- yielding API.
---@type fun(cmd: string, args: string[]?, opts: table?): { stdout: string, stderr: string, exit_code: integer, timed_out: boolean }?, string?
function smelt.process.run(cmd, args, opts)
  return external_or_err(function(id) internal.process.__start_run(id, cmd, args, opts) end)
end

-- Run `cmd` like `smelt.process.run` and return its stdout without trailing
-- newlines, the way shell command substitution does. Returns `(nil, err)`
-- when the command cannot start, times out or exits with a non-zero status;
-- `err` names the command and ends with its stderr. Accepts the same `opts`
-- and must run in the same contexts as `smelt.process.run`.
---@type fun(cmd: string, args: string[]?, opts: table?): string?, string?
function smelt.process.capture(cmd, args, opts)
  local result, err = smelt.process.run(cmd, args, opts)
  if not result then return nil, cmd .. ": " .. err end
  if result.timed_out then return nil, cmd .. " timed out" end
  if result.exit_code ~= 0 then
    local message = cmd .. " exited with status " .. result.exit_code
    local stderr = result.stderr:gsub("%s+$", "")
    if stderr ~= "" then message = message .. ": " .. stderr end
    return nil, message
  end
  return (result.stdout:gsub("[\r\n]+$", "")), nil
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
---@type fun(opts: { cwd: string?, context: integer?, revision: string?, base: string?, paths: string[]? }?): smelt.git.Snapshot?, string?
function smelt.git.diff(opts)
  require_yieldable("smelt.git.diff")
  local job
  smelt.task.external(function(id) job = internal.git.__start_diff(id, opts) end)
  return job:take()
end

--- Read the repository that contains `cwd` (default: the runtime workspace):
--- its root, branch, upstream, remotes with browser URLs, and default branch.
--- Yields inside `smelt.spawn`. Reads local refs and config only; no fetch
--- runs. Returns `nil, err` outside a Git repository.
---@type fun(opts: { cwd: string? }?): smelt.git.Repo?, string?
function smelt.git.repo(opts)
  require_yieldable("smelt.git.repo")
  local job
  smelt.task.external(function(id) job = internal.git.__start_repo(id, opts or {}) end)
  return job:take()
end

--- Load up to 50 commits, including merge commits.
--- `branch` restricts history to base..HEAD; base defaults to main, then master.
--- Pass returned `head`, `base_id` as `base`, and an accumulated `skip` for stable pagination.
--- `more` indicates another page. No network operations are performed.
--- `paths` keeps only commits that touch those pathspecs, relative to `cwd`.
---@type fun(opts: { cwd: string?, base: string?, branch: boolean?, head: string?, skip: integer?, paths: string[]? }?): { commits: smelt.git.Commit[], base: string?, base_id: string?, head: string?, more: boolean }?, string?
function smelt.git.history(opts)
  require_yieldable("smelt.git.history")
  local job
  smelt.task.external(function(id) job = internal.git.__start_history(id, opts or {}) end)
  return job:take()
end

-- Start a file change job and wait for its outcome.
local function change(name, diff, file, action, last)
  require_yieldable(name)
  local job
  smelt.task.external(function(id) job = internal.git.__start_change(id, diff, file, action, last) end)
  return job:take()
end

--- Stage, unstage, or toggle files from a Git snapshot. File indices are
--- one-based. Optional last selects an inclusive range within one section.
--- Toggle stages unstaged entries and unstages staged entries in one operation.
--- Updates the real index, never worktree contents, off the UI thread. Yields
--- inside `smelt.spawn`. Returns `true`, or `nil, error` when the change did
--- not report success; a cancellation or timeout may need a refresh to verify
--- the repository state. Snapshots never change: load a fresh one with
--- `smelt.git.diff` to show the result.
---@type fun(diff: smelt.diff.Diff, file: integer, action: "stage"|"unstage"|"toggle", last: integer?): true?, string?
function smelt.git.index(diff, file, action, last)
  return change("smelt.git.index", diff, file, action, last)
end

--- Throw away unstaged changes to files of a Git snapshot: tracked files
--- return to their staged content and new files, untracked or added with
--- `git add -N`, are deleted. Staged
--- changes stay. File indices are one-based; optional last selects an
--- inclusive range, all in the unstaged section. Returns like
--- `smelt.git.index`.
---@type fun(diff: smelt.diff.Diff, file: integer, last: integer?): true?, string?
function smelt.git.discard(diff, file, last)
  return change("smelt.git.discard", diff, file, "discard", last)
end

-- Start a hunk change job and wait for its outcome.
local function change_hunks(name, diff, first, last, action)
  require_yieldable(name)
  local job
  smelt.task.external(function(id) job = internal.git.__start_hunk_change(id, diff, first, last, action) end)
  return job:take()
end

--- Stage, unstage, or toggle the hunks that rows `first` to `last` of a Git
--- snapshot's document select, as fugitive does in a diff. Rows are 1-based
--- and inclusive. A row in a hunk, a change with the context the document
--- first shows around it, selects the hunk, even after folds are expanded; a
--- file header row selects the whole file; other unchanged rows select
--- nothing. Selected changes must belong to one section. Modified text files
--- change in one `git apply`, which fails without changes when the index
--- moved on. New, deleted, renamed, binary and unmerged files change only as
--- a whole. Returns like `smelt.git.index`; nil, error when the rows select
--- no change.
---@type fun(diff: smelt.diff.Diff, first: integer, last: integer, action: "stage"|"unstage"|"toggle"): true?, string?
function smelt.git.index_hunks(diff, first, last, action)
  return change_hunks("smelt.git.index_hunks", diff, first, last, action)
end

--- Throw away the unstaged hunks that rows `first` to `last` select, chosen
--- as `smelt.git.index_hunks` chooses them. Returns like `smelt.git.discard`.
---@type fun(diff: smelt.diff.Diff, first: integer, last: integer): true?, string?
function smelt.git.discard_hunks(diff, first, last)
  return change_hunks("smelt.git.discard_hunks", diff, first, last, "discard")
end

--- Line totals of commits against their first parent, keyed by full commit ID:
--- `{ [id] = { additions, deletions, binary } }`. Git diffs every listed commit,
--- so load a history page first and its totals after. `commits` are full or
--- abbreviated hexadecimal IDs; revision syntax is rejected. `paths` counts
--- only lines within those pathspecs, relative to `cwd`.
---@type fun(opts: { cwd: string?, commits: string[], paths: string[]? }): table<string, { additions: integer, deletions: integer, binary: boolean }>?, string?
function smelt.git.stats(opts)
  require_yieldable("smelt.git.stats")
  local job
  smelt.task.external(function(id) job = internal.git.__start_stats(id, opts) end)
  return job:take()
end

-- Stop the supervised shell job `id` and return its bounded output. Yields until
-- containment termination and removes the completed job. Returns `({ text },
-- nil)` on success or `(nil, err)` when the job does not exist or cannot stop.
---@type fun(id: string): { text: string }?, string?
function smelt.process.stop(id)
  return external_or_err(function(task_id) internal.process.__start_stop(task_id, id) end)
end

-- Perform an HTTP GET against `url`. Yields the calling coroutine until the
-- response lands; the runtime stays responsive throughout. `opts` accepts
-- `headers`, `timeout_secs`, `max_redirects`, `max_response_bytes`, and
-- `max_retries`. The total timeout includes retries. `truncated` reports that
-- the body limit was reached. Non-UTF-8 response bytes are base64 encoded in
-- `body` and reported by `body_encoding = "base64"`. Cancellation of the parent
-- task drops the in-flight request and raises `cancelled` from this call.
---@type fun(url: string, opts: table?): { status: integer, final_url: string, body: string, body_encoding: string?, headers: table, truncated: boolean }?, string?
function smelt.http.get(url, opts)
  return external_or_err(function(id) internal.http.__start_get(id, url, opts) end)
end

-- Perform an HTTP POST against `url` with `body` bytes. Yields the calling
-- coroutine until the response lands. Same return shape as `smelt.http.get`.
---@type fun(url: string, body: string?, opts: table?): { status: integer, final_url: string, body: string, body_encoding: string?, headers: table, truncated: boolean }?, string?
function smelt.http.post(url, body, opts)
  return external_or_err(function(id) internal.http.__start_post(id, url, body, opts) end)
end

--- Run an authenticated request against a provider-owned endpoint using
--- smelt-managed credentials. Credentials stay in Rust; Lua receives only
--- the HTTP status and body. `opts.path` must be an absolute path without a
--- URL scheme; `opts.method` defaults to `GET`.
---@type fun(provider: string, opts: { path: string, method: string?, body: string? }): { status: integer, body: string }?, string?
function smelt.auth.request(provider, opts)
  return external_or_err(function(id) internal.auth.__start_request(id, provider, opts or {}) end)
end

--- Fetch parsed managed-provider usage. Credentials stay in Rust; Lua receives
--- provider-neutral rows with `{ label, used, limit, reset_at? }`.
--- `reset_at` is Unix seconds, formatted by the consumer.
--- Supported for `codex`, `kimi-code`, and `claude-code` (asks the installed
--- Claude Code without a model request). Codex also reports plan and credits.
--- Codex and Claude Code report `reset_credits` as `{ count, inventory?, options? }`:
--- `inventory` holds `{ expires_at? }` entries, and Claude Code lists the reset
--- kinds to choose from as `options` of `{ id, label, description, count, expires_at? }`.
---@type fun(provider: string): { summary: table?, limits: table[], plan: string?, credits: string?, reset_credits: table? }?, string?
function smelt.auth.managed_usage(provider)
  return external_or_err(function(id) internal.auth.__start_managed_usage(id, provider) end)
end

--- Redeem one usage limit reset credit of `provider` (`codex` or `claude-code`)
--- using credentials matching `opts.scope`, a `usage_scope(provider)` value.
--- `opts.credit_id` names the reset option to spend when the report lists
--- `reset_credits.options`. Reuse `opts.request_id` when retrying an uncertain
--- outcome to avoid a second redemption. Returns the provider's message, or
--- `nil, err`.
---@type fun(provider: string, opts: { scope: string, request_id: string, credit_id: string? }): string?, string?
function smelt.auth.redeem_usage_reset(provider, opts)
  local result, err = external_or_err(function(id)
    internal.auth.__start_redeem_usage_reset(id, provider, opts.scope, opts.request_id, opts.credit_id)
  end)
  return result and result.message, err
end

-- Run ripgrep with `pattern` over `path` off the main thread. Yields the
-- calling coroutine until the child exits; must be called from inside
-- `smelt.spawn(fn)` or a `tool.execute`. `opts` accepts the same fields
-- as the underlying `smelt.grep` namespace (`mode`,
-- `case_insensitive`, `multiline`, `line_numbers`, `before_context`,
-- `after_context`, `context`, `glob`, `type`, `include_ignored`,
-- `timeout_secs`). Returns
-- `({ stdout, stderr, exit_code, timed_out }, nil)` on success or
-- `(nil, err)` on spawn failure. Cancellation kills the child (SIGKILL)
-- and `smelt.task.external` raises `cancelled`. Exit code 1 (no match)
-- is not an error - inspect `exit_code` on the result.
---@type fun(pattern: string, path: string, opts: table?): { stdout: string, stderr: string, exit_code: integer, timed_out: boolean }?, string?
function smelt.grep.run(pattern, path, opts)
  return external_or_err(function(id) internal.grep.__start_run(id, pattern, path, opts) end)
end
