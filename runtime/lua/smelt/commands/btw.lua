-- Built-in /btw command. Asks a side question and renders the answer in
-- a docked dialog. The auxiliary request inherits the live session so it
-- can reuse the same cached prefix as the main conversation, and an agent
-- backend continues its own copy of it. It defaults to the active model,
-- since a cheaper model may not fit the whole history.

local kit = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("btw")

local MAX_TOOL_CALL_RESTARTS = 2
local TOOL_DENIED_MESSAGE = "Tool use is not allowed for /btw. Respond with text only."
local WAITING_FRAMES = { ".  ", ".. ", "..." }
local WAITING_FRAME_MS = 350

local function build_question(question)
  return "The user is asking a quick side question while working on something else. "
    .. "Answer concisely and directly.\n\n"
    .. "Under no circumstances use tools; any tool call will be denied and you must answer with text only.\n\n"
    .. "Question: " .. question
end

local function clone_messages(messages)
  local out = {}
  for i, msg in ipairs(messages or {}) do
    out[i] = msg
  end
  return out
end

local function build_base_messages(prompt)
  local out = clone_messages(smelt.session.model_messages())
  table.insert(out, { role = "user", content = prompt })
  return out
end

local function append_tool_denials(messages, assistant_response)
  local out = clone_messages(messages)
  table.insert(out, assistant_response)
  for _, call in ipairs(assistant_response.tool_calls or {}) do
    table.insert(out, {
      role = "tool",
      tool_call_id = call.id,
      content = TOOL_DENIED_MESSAGE,
      is_error = true,
    })
  end
  return out
end

smelt.cmd.register("btw", function(args)
  local question = args or ""
  if question == "" then
    smelt.notify.error("usage: /btw <question>")
    return
  end

  smelt.spawn(function()
    local buf = smelt.buf.new({ readonly = true })
    local stream = smelt.transcript.stream(buf)
    local closed = false
    local waiting = false
    local waiting_frame = 0
    local waiting_timer

    local function render_waiting()
      if not waiting then return end
      waiting_frame = waiting_frame % #WAITING_FRAMES + 1
      buf:set_lines({ {
        { text = WAITING_FRAMES[waiting_frame], style = { dim = true, italic = true } },
      } })
    end

    local function stop_waiting()
      waiting = false
      if waiting_timer then
        waiting_timer:remove()
        waiting_timer = nil
      end
    end

    local function start_waiting()
      stop_waiting()
      waiting = true
      waiting_frame = 0
      render_waiting()
      waiting_timer = smelt.timer.every(WAITING_FRAME_MS, render_waiting)
    end

    local function show_error(kind, message)
      stream:reset()
      local lines = {}
      for line in ("error (" .. kind .. "): " .. message .. "\n"):gmatch("([^\n]*)\n") do
        lines[#lines + 1] = { { text = line, style = "ErrorMsg" } }
      end
      buf:set_lines(lines)
    end

    local prompt = build_question(question)
    local restarts = 0

    -- Without `messages`, the request inherits the live history, which
    -- agent backends hold themselves. A retry after denied tool calls has
    -- to spell out the exchange it continues.
    local function send(messages, retrying_after_tool_denial)
      if closed then return end
      start_waiting()
      smelt.engine.ask({
        inherit = true,
        messages = messages,
        question = messages == nil and prompt or nil,
        model = smelt.model.preferred("btw") or smelt.signal.get("model"),
        on_draft_rejected = function()
          if closed then return end
          stream:reset()
          start_waiting()
        end,
        on_delta = function(delta)
          if closed then return end
          if delta ~= "" then
            stop_waiting()
            stream:append(delta)
          end
        end,
        on_response = function(response, err)
          if closed then return end
          stop_waiting()
          if err then
            show_error(err.kind, err.message)
            return
          end
          if response and response.tool_calls and #response.tool_calls > 0 then
            if not retrying_after_tool_denial then
              stream:reset()
              send(append_tool_denials(messages or build_base_messages(prompt), response), true)
              return
            end
            if restarts < MAX_TOOL_CALL_RESTARTS then
              restarts = restarts + 1
              stream:reset()
              send(nil, false)
              return
            end
            show_error("invalid_response", "model kept requesting tools")
            return
          end
          stream:finish((response and response.content) or "")
        end,
      })
    end

    send(nil, false)

    local question_leaf = kit.text({ { { text = question, style = { fg = false, bold = true } } } })
    local answer_leaf = smelt.ui.text({ buf = buf, interactive = true, wrap = false })

    smelt.dialog.new({
      name       = TARGET,
      kind       = "sheet",
      title      = "btw",
      context    = smelt.model.preferred("btw") or smelt.signal.get("model"),
      hints      = { { "esc", "close" }, { "f1", "keys" } },
      max_height = "70%",
      focus      = answer_leaf,
      panels     = {
        { question_leaf },
        { kit.gap(), height = 1 },
        { answer_leaf },
      },
      on_close   = function()
        closed = true
        stop_waiting()
        stream:reset()
      end,
      scope = "dialog.view",
    }):wait()
  end)
end, { desc = "ask a side question", args = { "<question>" } })
