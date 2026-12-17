-- Curated discovery tips for obscure but useful Smelt interactions.
--
-- Users can add their own tips with
-- `smelt.tips.register({ id = "mine", text = "..." })`; setting
-- `smelt.settings.show_tips = false` disables both banner and prompt tips.

local M = {}
smelt.tips = M

local prompt_tips = {}
local prompt_by_id = {}

-- The keys the banner lists under the version.
local banner_keys = { { "f1", "help" }, { "/", "commands" }, { "@", "attach" }, { "!", "shell" } }

local ROTATE_MS = 12000
local current_tip_id = nil
local last_tip_at = nil
local focused_tip_elapsed = 0

local function tips_enabled()
  if not smelt.settings then return true end
  local ok, value = pcall(function() return smelt.settings.show_tips end)
  if not ok then return true end
  return value ~= false
end

local function vim_enabled()
  if not smelt.settings then return false end
  local ok, value = pcall(function() return smelt.settings.vim end)
  return ok and value == true
end

local function app_focused()
  if not smelt.terminal or not smelt.terminal.is_focused then return true end
  local ok, value = pcall(smelt.terminal.is_focused)
  return not ok or value ~= false
end

local function tip_visible(tip)
  if tip.when == "vim_enabled" then return vim_enabled() end
  if tip.when == "vim_disabled" then return not vim_enabled() end
  if type(tip.when) == "function" then
    local ok, visible = pcall(tip.when)
    return ok and visible == true
  end
  return true
end

local function normalize_tip(tip)
  if type(tip) ~= "table" then
    error("smelt.tips.register: tip must be a table", 3)
  end
  if type(tip.id) ~= "string" or tip.id == "" then
    error("smelt.tips.register: tip.id must be a non-empty string", 3)
  end
  if type(tip.text) ~= "string" or tip.text == "" then
    error("smelt.tips.register: tip.text must be a non-empty string", 3)
  end
  return {
    id = tip.id,
    text = tip.text,
    detail = tip.detail,
    key = tip.key,
    action = tip.action,
    scope = tip.scope,
    mode = tip.mode,
    when = tip.when,
  }
end

local function index_tips()
  prompt_by_id = {}
  for i, tip in ipairs(prompt_tips) do
    prompt_by_id[tip.id] = i
  end
end

--- A discovery tip shown in the prompt bar.
---@class smelt.tips.Tip
---@field id string Stable identifier. Registering an existing `id` replaces that tip.
---@field text string Short tip text.
---@field detail? string Longer explanation.
---@field key? string Static key label. For rebindable shortcuts, use `action` instead.
---@field action? string Show the active bindings of this action instead of a fixed label.
---@field scope? string Keymap scope for `action` (default `prompt`).
---@field mode? string Keymap mode for `action` (default `i`).
---@field when? "vim_enabled"|"vim_disabled"|fun(): boolean Show the tip only while the condition holds. Defaults to always.

--- Register a prompt tip, or replace the tip with the same `id`. Returns a
--- `Reg` whose `:remove()` drops the tip unless a later registration replaced
--- it. Raises when `id` or `text` is not a non-empty string.
---@tier ui_host
---@type fun(tip: smelt.tips.Tip): smelt.Reg
function smelt.tips.register(tip)
  tip = normalize_tip(tip)
  local idx = prompt_by_id[tip.id]
  if idx then
    prompt_tips[idx] = tip
  else
    prompt_tips[#prompt_tips + 1] = tip
    prompt_by_id[tip.id] = #prompt_tips
  end
  return smelt.reg.new(function()
    local i = prompt_by_id[tip.id]
    if not i or prompt_tips[i] ~= tip then return end
    table.remove(prompt_tips, i)
    index_tips()
  end)
end

-- Resolve only the tip being shown, after user keymaps have loaded.
local function resolve_tip(tip)
  if not tip.action then return tip end
  local keys = smelt.keymap.keys_for(tip.scope or "prompt", tip.action, tip.mode or "i")
  if #keys == 0 then return nil end
  for i, key in ipairs(keys) do keys[i] = smelt.keymap.label(key) end
  local result = normalize_tip(tip)
  result.key = table.concat(keys, " / ")
  return result
end

--- The registered prompt tips, in registration order.
---@tier ui_host
---@type fun(): smelt.tips.Tip[]
function smelt.tips.list()
  local out = {}
  for i, tip in ipairs(prompt_tips) do
    out[i] = normalize_tip(tip)
  end
  return out
end

local function next_bound_tip(tips, index)
  for _ = 1, #tips do
    local tip = resolve_tip(tips[index])
    if tip then return tip end
    index = index % #tips + 1
  end
end

-- Ignores show_tips: an explicit /tip should always answer.
function M._random_tip()
  local visible = {}
  for _, tip in ipairs(prompt_tips) do
    if tip_visible(tip) then visible[#visible + 1] = tip end
  end
  if #visible == 0 then return nil end
  return next_bound_tip(visible, math.random(#visible))
end

function M._prompt_tip()
  if not tips_enabled() or #prompt_tips == 0 then return nil end
  local visible = {}
  local current_idx = nil
  for _, tip in ipairs(prompt_tips) do
    if tip_visible(tip) then
      visible[#visible + 1] = tip
      if tip.id == current_tip_id then current_idx = #visible end
    end
  end
  if #visible == 0 then return nil end

  local now = smelt.time.monotonic_ms()

  if not current_idx then current_idx = 1 end
  if app_focused() then
    if not last_tip_at then
      last_tip_at = now
    elseif now - last_tip_at > ROTATE_MS * 2 then
      last_tip_at = now
      focused_tip_elapsed = 0
    else
      focused_tip_elapsed = focused_tip_elapsed + now - last_tip_at
      last_tip_at = now
      if focused_tip_elapsed >= ROTATE_MS then
        current_idx = (current_idx % #visible) + 1
        focused_tip_elapsed = focused_tip_elapsed % ROTATE_MS
      end
    end
  else
    last_tip_at = nil
  end

  local tip = next_bound_tip(visible, current_idx)
  current_tip_id = tip and tip.id
  return tip
end

function M._banner_lines()
  if not tips_enabled() then return nil end
  local spans = {}
  for i, pair in ipairs(banner_keys) do
    if i > 1 then spans[#spans + 1] = { text = "   " } end
    spans[#spans + 1] = { text = pair[1] }
    spans[#spans + 1] = { text = " " .. pair[2], style = { fg = "Comment" } }
  end
  return { { text = "", style = { dim = true } }, { spans = spans } }
end

local function register_all(list)
  for _, tip in ipairs(list) do
    smelt.tips.register(tip)
  end
end

local interaction_tips = {
  {
    id = "steer.response",
    action = "steer",
    text = "steer the current response without waiting for it to finish",
  },
  {
    id = "enter.queue",
    action = "submit",
    text = "while the agent is running, queue your prompt for the next turn",
  },
  {
    id = "enter.empty",
    action = "submit",
    text = "on an empty prompt, continue the turn or advance queued messages",
  },
  {
    id = "pane.focus",
    key = "ctrl+w",
    text = "then w/j/k/h/l/p switches between prompt and transcript",
  },
  {
    id = "dialog.digits",
    key = "1-9",
    text = "in dialogs, press a number to jump to or choose that option",
  },
  {
    id = "dialog.nav",
    key = "ctrl+j/k",
    text = "lists and dialogs also navigate with ctrl+j/k or ctrl+n/p",
  },
  {
    id = "dialog.dismiss",
    key = "esc / ctrl+c",
    text = "dismisses most dialogs",
  },
  {
    id = "dialog.resize.drag",
    text = "drag a dialog's top border to resize it",
  },
  {
    id = "esc.unqueue",
    key = "esc",
    text = "brings queued messages back into the prompt for editing",
  },
  {
    id = "esc.esc.cancel",
    key = "esc esc",
    text = "cancels the running turn",
  },
  {
    id = "esc.esc.rewind",
    key = "esc esc",
    text = "when the agent is idle, rewinds the last turn",
  },
  {
    id = "process.detach",
    key = "ctrl+g",
    text = "move a running command or agent the agent waits for to the background so it can continue",
  },
}

local editing_tips = {
  {
    id = "newline.insert",
    action = "newline",
    text = "insert a newline without sending the prompt",
  },
  {
    id = "editor.external",
    action = "edit_in_editor",
    text = "open the prompt in $EDITOR",
  },
  {
    id = "stash.input",
    action = "stash",
    text = "stash your draft while you inspect the transcript",
  },
  {
    id = "killring.yankpop",
    action = "yank_pop",
    text = "after a yank, cycle older killed text",
  },
  {
    id = "path.complete",
    key = "tab",
    text = "after a file path, complete files and folders like a shell",
  },
  {
    id = "mode.cycle",
    key = "shift+tab",
    text = "cycle agent modes without opening a menu",
  },
  {
    id = "reasoning.cycle",
    key = "ctrl+t",
    text = "cycle reasoning effort for the next request",
  },
  {
    id = "paste.image",
    action = "paste_image",
    text = "paste an image from the clipboard into the prompt",
  },
  {
    id = "selection.extend",
    key = "shift+arrows",
    text = "select text; shift+alt+arrows select by word",
  },
  {
    id = "prompt.resize.drag",
    text = "drag the prompt's top bar to resize the prompt",
  },
  {
    id = "prompt.resize.reset",
    text = "double-click the prompt's top bar to reset prompt height",
  },
}

local settings_tips = {
  {
    id = "settings.discover",
    text = "toggle settings like show_tokens, show_cost, vim, and auto_compact in init.lua",
  },
  {
    id = "settings.file_icons",
    text = "set smelt.settings.file_icons = true if your terminal font supports Nerd Font icons",
  },
  {
    id = "settings.notifications",
    text = "set smelt.settings.notifications.turn_end = true for persistent turn-end notifications",
  },
  {
    id = "config.reload",
    key = "f5",
    text = "reload Lua config without restarting",
  },
}

local command_tips = {
  {
    id = "commands.discover",
    key = "/",
    text = "try /resume, /session, /compact, /fork, /ps, /color",
  },
  {
    id = "commands.theme",
    key = "/theme",
    text = "preview bundled UI and syntax themes",
  },
  {
    id = "commands.btw",
    key = "/btw",
    text = "ask a side question without steering the main turn",
  },
  {
    id = "commands.reflect",
    key = "/reflect",
    text = "have the agent review its own plan and changes",
  },
  {
    id = "commands.simplify",
    key = "/simplify",
    text = "ask the agent to find a simpler approach",
  },
  {
    id = "commands.copy",
    key = "/copy 3",
    text = "copy the last message, or the last N messages, to the clipboard",
  },
  {
    id = "commands.handoff",
    key = "/handoff",
    text = "write a continuation note for another agent or future session",
  },
  {
    id = "commands.brief",
    key = "/brief",
    text = "ask the agent to summarize planned or completed changes compactly",
  },
  {
    id = "commands.skills",
    key = "/skills",
    text = "show available skills and where they were loaded from",
  },
  {
    id = "commands.mcp",
    key = "/mcp",
    text = "show MCP servers, lifecycle state, and available tool names",
  },
  {
    id = "commands.model",
    key = "/model",
    text = "switch models, or open the model picker with no argument",
  },
  {
    id = "commands.notify",
    key = "/notify",
    text = "ask for a terminal notification when the current turn finishes",
  },
  {
    id = "commands.usage",
    key = "/usage",
    text = "check session cost and provider usage limits",
  },
  {
    id = "cli.worktree",
    key = "smelt --worktree NAME",
    text = "create or enter a managed git worktree before starting a task",
  },
  {
    id = "commands.messages",
    key = "/messages",
    text = "review recorded errors, warnings, and notices",
  },
}

local transcript_tips = {
  {
    id = "transcript.search",
    key = "/ and ?",
    text = "search the transcript forward or backward",
  },
  {
    id = "transcript.fold",
    key = "enter / za",
    text = "in the transcript, toggle folded blocks; zR/zM opens or closes all",
  },
  {
    id = "transcript.open.action",
    key = "ctrl+click / gf",
    text = "open transcript links, emails, and file paths",
  },
  {
    id = "transcript.back",
    key = "ctrl+c",
    text = "in the transcript, return focus to the prompt",
  },
  {
    id = "history.search",
    key = "ctrl+r",
    text = "search prompt history; enter restores the match",
    when = "vim_disabled",
  },
  {
    id = "resume.filter",
    key = "ctrl+w",
    text = "in /resume, toggle between this workspace and all sessions",
  },
  {
    id = "list.delete",
    key = "ctrl+x",
    text = "in /resume, /ps and /subagents, delete, kill or stop the highlighted item",
  },
}

local vim_tips = {
  {
    id = "vim.history",
    key = "ctrl+j/k",
    text = "in vim normal mode, move through prompt history",
    when = "vim_enabled",
  },
  {
    id = "vim.pages",
    key = "ctrl+u/d",
    text = "in vim normal mode, scroll half a page up or down",
    when = "vim_enabled",
  },
  {
    id = "vim.redo",
    key = "ctrl+r",
    text = "in vim normal mode, redo the last undone prompt edit",
    when = "vim_enabled",
  },
  {
    id = "vim.visual",
    key = "v / shift+v",
    text = "in vim normal mode, start character or line visual selection",
    when = "vim_enabled",
  },
  {
    id = "vim.visual.submit",
    key = "enter / ctrl+enter / ctrl+q",
    text = "with a prompt visual selection, send, queue, or steer only that selection",
    when = "vim_enabled",
  },
  {
    id = "vim.horizontal",
    key = "zh / zl",
    text = "in vim mode, pan horizontally through long transcript lines",
    when = "vim_enabled",
  },
}

for _, list in ipairs({
  interaction_tips,
  editing_tips,
  settings_tips,
  command_tips,
  transcript_tips,
  vim_tips,
}) do
  register_all(list)
end

-- Tips close the banner, after lines about the build.
smelt.banner.source("tips", M._banner_lines, { order = 100 })

return M
