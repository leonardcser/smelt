-- Built-in /btw command. Asks side questions in a docked chat. Each request
-- continues the live session, so it can reuse the same cached prefix as the
-- main conversation, and an agent backend continues its own copy of it. It
-- defaults to the active model, since a cheaper model may not fit the whole
-- history.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local hints = require("smelt.chrome.hints")
local choices = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("btw")

local WAITING_FRAMES = { ".  ", ".. ", "..." }
local WAITING_FRAME_MS = 350
local FORK_TITLE_WIDTH = 60

smelt.keymap.scope("btw", {
  desc = "/btw dialog",
  extends = "dialog.view",
  actions = {
    follow_up = "Move between the answers and the follow-up input",
    fork      = "Save the conversation and this chat as a new session",
  },
  keys = { { "", "<Tab>", "follow_up" }, { "n", "f", "fork" } },
})

local function build_question(question)
  return "The user is asking a quick side question while working on something else. "
    .. "Answer concisely and directly.\n\n"
    .. "Under no circumstances use tools; any tool call will be denied and you must answer with text only.\n\n"
    .. "Question: " .. question
end

local function extend(messages, ...)
  local out = {}
  for i, msg in ipairs(messages) do out[i] = msg end
  for _, msg in ipairs({ ... }) do out[#out + 1] = msg end
  return out
end

-- The row under the chat: waiting dots or an error, or nothing.
local function notice_row()
  local buf = smelt.buf.new({ readonly = true })
  local timer
  local row = { win = smelt.ui.text({ buf = buf }) }

  local function show(lines)
    buf:set_lines(extend({ "" }, table.unpack(lines)))
  end

  function row.clear()
    if timer then timer:remove() end
    timer = nil
    show({})
  end

  function row.wait()
    row.clear()
    local step = 0
    local function render()
      step = step % #WAITING_FRAMES + 1
      show({ { { text = WAITING_FRAMES[step], style = { dim = true, italic = true } } } })
    end
    render()
    timer = smelt.timer.every(WAITING_FRAME_MS, render)
  end

  function row.error(message)
    row.clear()
    local lines = {}
    for line in (message .. "\n"):gmatch("([^\n]*)\n") do
      lines[#lines + 1] = { { text = line, style = "ErrorMsg" } }
    end
    show(lines)
  end

  row.clear()
  return row
end

local function open_chat(first_question)
  local buf = smelt.buf.new({ readonly = true })
  local stream = smelt.transcript.stream(buf)
  local chat = smelt.ui.text({ buf = buf, interactive = true, wrap = false })
  local notice = notice_row()
  local input = smelt.input.new({
    placeholder = "ask a follow-up" .. glyphs.ell,
    pad_left = frame.PAD, pad_right = frame.PAD, scrollbar = false, wrap = true,
  })
  local input_win = input:win()
  local model = smelt.model.preferred("btw") or smelt.signal.get("model")

  local closed, pending = false, false
  -- The answered questions, as `{ question, response }`.
  local answered = {}
  -- How many of them the latest fork holds.
  local forked, forking = 0, false

  local function fail(message)
    pending = false
    stream:discard()
    notice.error(message)
  end

  local function ask(question)
    pending = true
    stream:user(question)
    notice.wait()
    local messages = {}
    for _, turn in ipairs(answered) do
      messages[#messages + 1] = { role = "user", content = build_question(turn.question) }
      messages[#messages + 1] = turn.response
    end
    messages[#messages + 1] = { role = "user", content = build_question(question) }
    -- A request that cannot be sent raises, with a traceback below the message.
    local sent, send_err = pcall(smelt.engine.ask, {
      inherit = true,
      with_history = true,
      text_only = true,
      messages = messages,
      model = model,
      on_draft_rejected = function()
        if closed then return end
        stream:discard()
        notice.wait()
      end,
      on_delta = function(delta)
        if closed or delta == "" then return end
        notice.clear()
        stream:append(delta)
      end,
      on_response = function(response, err)
        if closed then return end
        if err then return fail("error (" .. err.kind .. "): " .. err.message) end
        pending = false
        notice.clear()
        stream:finish(response.content)
        answered[#answered + 1] = { question = question, response = response }
        hints.refresh()
      end,
    })
    if not sent then fail("error: " .. tostring(send_err):match("[^\n]*")) end
  end

  local function follow_up()
    local question = smelt.text.trim(input:text())
    if pending or question == "" then return end
    input:set_text("")
    chat:focus()
    ask(question)
    chat:set_scroll("tail")
  end

  local function can_fork() return #answered > forked and not forking end

  local function fork()
    hints.refresh()
    local count, messages = #answered, {}
    for _, turn in ipairs(answered) do
      messages[#messages + 1] = { role = "user", content = turn.question }
      messages[#messages + 1] = { role = "assistant", content = turn.response.content }
    end
    local id, err = smelt.session.fork_aside({
      messages = messages,
      title = smelt.text.fit(answered[1].question:match("[^\n]+"), FORK_TITLE_WIDTH, { pad = false }),
    })
    forking = false
    if id then
      forked = count
      smelt.notify.success("fork saved, open it with /resume")
    else
      local message = "failed to save fork: " .. err
      if closed or pending then smelt.notify.error(message) else notice.error(message) end
    end
    hints.refresh()
  end

  chat:on("resized", function() stream:width(chat:content_width()) end)
  chat:on("focus", hints.refresh)
  input_win:on("focus", hints.refresh)
  input_win:key("enter", follow_up)
  input_win:key("esc", function() chat:focus() end)

  ask(first_question)

  smelt.dialog.new({
    name       = TARGET,
    kind       = "sheet",
    title      = "btw",
    context    = model,
    hints      = function()
      if input_win:focused() then return { { "enter", "send" }, { "esc", "back" }, { "f1", "keys" } } end
      local list = { { action = "follow_up", label = "follow up" } }
      if can_fork() then list[#list + 1] = { action = "fork" } end
      return extend(list, { "esc", "close" }, { "f1", "keys" })
    end,
    max_height = "70%",
    focus      = chat,
    panels     = {
      { chat, height = "grow" },
      { notice.win, height = "fit" },
      { input_win, height = "fit" },
    },
    on_close   = function()
      closed = true
      notice.clear()
      stream:reset()
    end,
    scope      = "btw",
    actions    = {
      follow_up = function()
        if input_win:focused() then chat:focus() else input_win:focus() end
      end,
      fork = function()
        if input_win:focused() then return false end
        if not can_fork() then return end
        -- Set before the task starts, so a second press cannot start another.
        forking = true
        smelt.spawn(fork)
      end,
    },
  }):wait()
end

smelt.cmd.register("btw", function(ctx)
  local question = smelt.text.trim(ctx.args[1] or "")
  if question == "" then
    smelt.notify.error("usage: /btw <question>")
    return
  end
  smelt.spawn(function() open_chat(question) end)
end, { desc = "ask a side question", args = { "<question>" } })
