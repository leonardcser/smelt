-- Session handles and receipts over the host's generic session call.

local internal = __smelt_internal

--- One session by its ID, whether it is this one, runs in another process or
--- is only saved, on any machine. It holds no connection, so it stays valid
--- while the session restarts. Methods that wait must run in a yieldable task
--- and return `nil, err, details?` on failure. Reading never wakes or disturbs
--- a session. What it saved stays readable when nobody runs it; anything else
--- then fails.
---@class smelt.sessions.Session
---@field id string Its ID, the same live and saved. On another machine the name of that one comes first, as in `dev-vm/<id>`.
---@field submit fun(self: smelt.sessions.Session, text: string, opts?: smelt.sessions.SubmitOpts): smelt.sessions.Receipt?, string? Queue literal text as a user turn, without slash commands, shell escapes or file expansion. Returns once the session accepted it. Raises for this session in a tool.
---@field receipt fun(self: smelt.sessions.Session, id: string): smelt.sessions.Receipt An earlier submission by its ID. Does not yield.
---@field ask fun(self: smelt.sessions.Session, question: string): string?, string? Ask a private question against the current model context. Runs no tools and adds nothing to the history.
---@field message fun(self: smelt.sessions.Session, text: string, opts?: smelt.sessions.MessageOpts): boolean?, string? Tell its model what another agent says, up to 4096 bytes. The model reads it in the running turn or starts one, and knows it does not come from the user. A session takes at most eight a minute.
---@field messages fun(self: smelt.sessions.Session, opts?: smelt.sessions.MessagesOpts): smelt.sessions.Page?, string? Read one page of the conversation, newest page first, rows oldest first.
---@field conversation fun(self: smelt.sessions.Session, opts?: smelt.sessions.ConversationOpts): smelt.sessions.Page?, string? Read every page as one.
---@field turns fun(self: smelt.sessions.Session, opts?: smelt.sessions.TurnsOpts): table?, string? List finished turns as `{ turns, more, expired_through? }`, oldest first. The session keeps the latest 128.
---@field turn fun(self: smelt.sessions.Session, id: integer): table?, string? Read a finished turn with its answer in `text`.
---@field submissions fun(self: smelt.sessions.Session): table[]?, string? List known submissions as `{ submission, key?, from?, state, turn? }`, newest first. `from` is the session that sent it, as it named itself.
---@field on_event fun(self: smelt.sessions.Session, handler: fun(event: table)): smelt.Reg Call `handler` with live events until removed. Events are hints: after `lagged` or `closed`, read `turns`. `closed` is last and has an `error` when the session could not be reached.
---@field status fun(self: smelt.sessions.Session): table?, string? Read the live state: model, mode, context, activity and more.
---@field steer fun(self: smelt.sessions.Session, text: string, turn?: integer): boolean?, string? Add text to a running turn. `turn` defaults to the one running now. Raises for this session in a tool.
---@field cancel fun(self: smelt.sessions.Session, turn?: integer): boolean?, string? Cancel a running turn. `turn` defaults to the one running now.
---@field run fun(self: smelt.sessions.Session, command: string, args?: string[]): table?, string? Run a slash command that allows control. Raises for this session in a tool.
---@field stop fun(self: smelt.sessions.Session): boolean?, string? End the process that runs it. Fails while it has work. The session stays saved.
---@field restart fun(self: smelt.sessions.Session): boolean?, string? Restart its process on the installed smelt. Fails while it has work.
---@field call fun(self: smelt.sessions.Session, method: string, params?: table): any, string?, table? Run any `sessions/*` method of the control protocol, such as `call("set_mode", { mode = "read" })`.

--- Options of a session's `submit`.
---@class smelt.sessions.SubmitOpts
---@field key? string Name for this text, 1 to 128 letters, digits, `-` or `_`. Submitting the same key and text again returns the first submission.

--- Options of a session's `message`.
---@class smelt.sessions.MessageOpts
---@field from? string Who speaks, on one line. Defaults to this session's ID.

--- Options of a session's `conversation`.
---@class smelt.sessions.ConversationOpts
---@field view? "display"|"content"|"full" `display` shows what the user typed and the assistant answered. `content` shows user input as the model read it, such as the prompt a command expanded to. `full` adds reasoning, tool calls and their results. Defaults to `display`.

--- Options of a session's `messages`.
---@class smelt.sessions.MessagesOpts: smelt.sessions.ConversationOpts
---@field limit? integer Rows, from 1 to 200. Defaults to 20. In the `full` view a step's tool results stay with it, so a page can hold more.
---@field before? string `before` of the page read last, to read older rows.

--- Options of a session's `turns`.
---@class smelt.sessions.TurnsOpts
---@field after? integer Only turns after this one.
---@field limit? integer From 1 to 128. Defaults to 32.

--- Part of a conversation, without notes meant only for the model.
---@class smelt.sessions.Page
---@field rows smelt.sessions.Row[] Oldest first.
---@field before? string Reads the next older page. Absent on the oldest one.
---@field skipped boolean An entry too large to return was left out.

--- One message of a conversation.
---@class smelt.sessions.Row
---@field role "user"|"assistant"|"tool" Who wrote it.
---@field text string Empty when a row holds only reasoning or tool calls.
---@field reasoning? string Only in the `full` view.
---@field tool_calls? { id: string, name: string, arguments: string }[] Only in the `full` view. `arguments` is JSON.
---@field tool_call_id? string The call a tool row answers.
---@field is_error? boolean The tool call failed.

--- One submission to one session. Dropping it or its wait never cancels work.
--- Any program that knows the session and the ID can use it, also after a
--- restart. It stays readable for as long as the session keeps the turn.
---@class smelt.sessions.Receipt
---@field id string Its submission ID. Store it to find the submission again with `Session:receipt`.
---@field session smelt.sessions.Session The session it was sent to.
---@field wait fun(self: smelt.sessions.Receipt): { turn: integer, text: string? }?, string?, { turn: integer, kind: string?, retry_at_ms: integer? }? Wait for its turn to finish. `text` is nil if the assistant returned none. On failure of a started turn the third value names it; cancellation has the kind `cancelled`. Raises for this session in a tool.
---@field state fun(self: smelt.sessions.Receipt): table?, string? Read the state now, such as `{ state = "queued" }`.
---@field cancel fun(self: smelt.sessions.Receipt): boolean?, string? Withdraw it from the queue, or cancel its own turn. Never touches another turn.

local Session, Receipt = {}, {}
Session.__index = Session
Receipt.__index = Receipt

local function call(self, name, method, params)
  return internal.await(name, internal.sessions.__call, self.id, method, params or {}, self.here)
end

local function accepted(result, err, details)
  if not result then return nil, err, details end
  return true
end

local function running(self, name)
  local status, err = call(self, name, "get")
  if not status then return nil, err end
  if not status.activity.turn then return nil, "no active turn" end
  return status.activity.turn
end

function Session:call(method, params) return call(self, "smelt.sessions.Session:call", method, params) end

function Session:submit(text, opts)
  local sent, err, details = call(self, "smelt.sessions.Session:submit", "send", { text = text, key = opts and opts.key })
  if not sent then return nil, err, details end
  return self:receipt(sent.submission)
end

function Session:receipt(id) return setmetatable({ id = id, session = self }, Receipt) end

function Session:ask(question) return call(self, "smelt.sessions.Session:ask", "ask", { text = question }) end

function Session:message(text, opts)
  local from = opts and opts.from or smelt.session.id()
  return accepted(call(self, "smelt.sessions.Session:message", "message", { from = from, text = text }))
end

function Session:messages(opts) return call(self, "smelt.sessions.Session:messages", "messages", opts) end

function Session:conversation(opts)
  local pages, skipped, before = {}, false, nil
  repeat
    local page, err = self:messages({ view = opts and opts.view, limit = 200, before = before })
    if not page then return nil, err end
    pages[#pages + 1] = page.rows
    skipped = skipped or page.skipped
    before = page.before
  until not before
  local rows = {}
  for i = #pages, 1, -1 do
    table.move(pages[i], 1, #pages[i], #rows + 1, rows)
  end
  return { rows = rows, skipped = skipped }
end

function Session:turns(opts) return call(self, "smelt.sessions.Session:turns", "turns", opts) end

function Session:turn(id) return call(self, "smelt.sessions.Session:turn", "turn", { turn = id }) end

function Session:submissions() return call(self, "smelt.sessions.Session:submissions", "submissions") end

function Session:status() return call(self, "smelt.sessions.Session:status", "get") end

function Session:steer(text, turn)
  local name = "smelt.sessions.Session:steer"
  local err
  if not turn then turn, err = running(self, name) end
  if not turn then return nil, err end
  return accepted(call(self, name, "steer", { text = text, turn = turn }))
end

function Session:cancel(turn)
  local name = "smelt.sessions.Session:cancel"
  local err
  if not turn then turn, err = running(self, name) end
  if not turn then return nil, err end
  return accepted(call(self, name, "cancel", { turn = turn }))
end

function Session:run(command, args)
  return call(self, "smelt.sessions.Session:run", "run", { command = command, args = args })
end

function Session:stop() return accepted(call(self, "smelt.sessions.Session:stop", "stop")) end

function Session:restart() return accepted(call(self, "smelt.sessions.Session:restart", "restart")) end

function Session:on_event(handler)
  local events = internal.sessions.__events(self.id, self.here)
  local reader = internal.read_stream(
    function(task_id) events:arm(task_id) end,
    handler,
    "sessions.event_handler_failed",
    function(event) return { session = self.id, event = event.event } end
  )
  return smelt.reg.compose(smelt.reg.new(function() events:close() end), reader)
end

function Receipt:wait()
  return call(self.session, "smelt.sessions.Receipt:wait", "wait", { submission = self.id })
end

function Receipt:state()
  return call(self.session, "smelt.sessions.Receipt:state", "submission", { submission = self.id })
end

function Receipt:cancel()
  return accepted(call(self.session, "smelt.sessions.Receipt:cancel", "withdraw", { submission = self.id }))
end

--- Return the session with this exact `id`. `dev-vm/<id>` is one of the machine
--- that `ssh` knows as `dev-vm`, which has smelt installed. Reads nothing, so an
--- unknown ID fails on first use.
---@tier host
---@type fun(id: string): smelt.sessions.Session
function smelt.sessions.get(id)
  if type(id) ~= "string" or id == "" then error("smelt.sessions.get: expected a session ID", 2) end
  return setmetatable({ id = id }, Session)
end
internal.remote.home("sessions.get", "caller")

--- Find the session at `id`, whose own part may be cut to 8 or more characters,
--- whether it runs or is only saved. Must run in a yieldable task. Returns
--- `nil, err` if none or several match.
---@tier host
---@type fun(id: string): smelt.sessions.Session?, string?
function smelt.sessions.find(id)
  local found, err = internal.await("smelt.sessions.find", internal.sessions.__find, id)
  if not found then return nil, err end
  return smelt.sessions.get(found)
end
internal.remote.home("sessions.find", "session")

--- Return this session. It keeps naming it after the user opens another one.
--- Raises until the session opens, so also while the config loads.
---@tier host
---@type fun(): smelt.sessions.Session
function smelt.sessions.current() return smelt.sessions.get(smelt.session.id()) end
internal.remote.home("sessions.current", "caller")

--- What `smelt.sessions.start` starts. Everything absent comes from the config.
---@class smelt.sessions.StartOpts
---@field task? string Its first prompt, or the next one of a session that continues.
---@field key? string Retry key, like the one of `submit`. Starting again with the same key continues the session it started before, and gives it the same task only once. Not together with `resume`.
---@field host? string Start it on this machine, by the name `ssh` knows it by. Its files, tools, keys and config are those of that machine.
---@field cwd? string Its working directory, relative to this session's. Defaults to this session's. With `host` both are the one a login starts in.
---@field resume? string Continue this session, in the directory it worked in. Not together with `cwd` or `host`. If it already runs, it is returned as it is and the other options do nothing.
---@field mode? string Defaults to this session's mode, also for a resumed session.
---@field model? string Model key.
---@field reasoning? string Reasoning effort.
---@field lua? string Lua it runs after its config, to give it a role: `"require('my.reviewer')"`. Sessions that it starts run it too.
---@field idle_exit? integer Exit after this many seconds without work. Reading it is not work. It stays saved and can be resumed. Without it the session runs until something stops it.
---@field unattended? boolean Nobody answers: calls that need approval are denied, and the model can't ask. Otherwise the session waits until someone does.
---@field approver? string Public key that signs approvals, as `smelt control --public-key` derives it.

--- Start a session in a process of its own and return it once it accepts work,
--- with the receipt of its `task` if it got one. On failure it returns nil and
--- the reason, and leaves no process.
--- It loads the same config and has no terminal. It belongs to nobody: it
--- outlives this process, and anything that knows its ID can use it. Its mode
--- and directory may not exceed the access of this session, or of the tool call
--- that starts it. On another machine only the mode counts, and the config there
--- says what it allows. Must run in a yieldable task. Raises in a command that
--- another process runs.
---@tier host
---@type fun(opts?: smelt.sessions.StartOpts): smelt.sessions.Session?, smelt.sessions.Receipt|string|nil
function smelt.sessions.start(opts)
  local started, err = internal.await("smelt.sessions.start", internal.sessions.__start, opts or {})
  if not started then return nil, err end
  local session = smelt.sessions.get(started.session)
  return session, started.submission and session:receipt(started.submission)
end
internal.remote.home("sessions.start", "session")

--- A live session as `smelt.sessions.live` returns it.
---@class smelt.sessions.LiveSession
---@field id string Session ID, as `smelt.sessions.get` takes it.
---@field title? string Session title, once it has one.
---@field host? string Its machine, if it is another one.
---@field cwd string Working directory.
---@field project string Name of the project it works in.
---@field branch string Empty outside Git.
---@field state "idle"|"busy"|"waiting"|"completed"|"needs_attention" What the session is doing.
---@field started_by? string The session that started it, as it named itself.
---@field created_at_ms integer When the session was created.
---@field since_ms integer When it entered its `state`.
---@field control boolean It accepts work and commands.
---@field headless boolean It runs one message without a terminal or control endpoint.
---@field messages boolean It accepts messages of other agents.
---@field same_project boolean It works in this session's repository, including linked worktrees, or in the same directory outside Git. On another machine, in a project of the same name.

--- Where `smelt.sessions` looks.
---@class smelt.sessions.HostOpts
---@field host? string Look on this machine instead, by the name `ssh` knows it by, or `@name` if it shares its sessions with this one.

--- List the running sessions, including this one. Must run in a yieldable task.
---@tier host
---@type fun(opts?: smelt.sessions.HostOpts): smelt.sessions.LiveSession[]?, string?
function smelt.sessions.live(opts)
  return internal.await("smelt.sessions.live", internal.sessions.__live, opts and opts.host)
end
internal.remote.home("sessions.live", "session")

--- Options of `smelt.sessions.list`.
---@class smelt.sessions.ListOpts: smelt.sessions.HostOpts
---@field started_by? string List only what this session started, by its ID.

--- List saved sessions other than the current one, newest first, reading
--- the store off the main thread. Must run in a yieldable task. Rows are
--- `{ id, host?, title?, slug?, subtitle?, mode?, cwd?, project?, worktree?, gone,
--- parent_id?, started_by?, updated_at_ms, created_at_ms, size_bytes? }`;
--- `subtitle` is the start of the first user message. `project` is
--- `{ name, root, current }`: the repository's main checkout the session
--- ran in (the directory itself outside Git), and whether it is the
--- current working directory's project. `worktree` names the linked
--- worktree the session ran in. `gone` is true once that directory, or
--- that worktree, no longer exists. `parent_id` is the session it was forked
--- from, `started_by` the one that started it.
--- Returns `nil, err` when the store cannot be read.
---@tier host
---@type fun(opts?: smelt.sessions.ListOpts): table[]?, string?
function smelt.sessions.list(opts)
  opts = opts or {}
  return internal.await("smelt.sessions.list", internal.sessions.__list, opts.host, opts.started_by)
end
internal.remote.home("sessions.list", "session")

--- One matching saved session.
---@class smelt.sessions.SearchMatch
---@field id string Saved session ID.
---@field history_index integer Latest matching history item, for `smelt.sessions.render_preview`.
---@field user_match boolean Whether any user prompt matched, even if the latest hit was a reply.

--- Find saved sessions whose user input, assistant replies or compaction
--- summaries contain `query`, ignoring case, using the full-text index off the
--- main thread. Must run in a yieldable task. Returns one match per session
--- in no particular order; queries shorter than three characters match
--- nothing. Returns `nil, err` when the index cannot be read.
---@tier host
---@type fun(query: string, opts?: smelt.sessions.HostOpts): smelt.sessions.SearchMatch[]?, string?
function smelt.sessions.search(query, opts)
  return internal.await("smelt.sessions.search", internal.sessions.__search, query, opts and opts.host)
end
internal.remote.home("sessions.search", "session")
