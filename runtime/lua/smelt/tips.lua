-- Curated discovery tips for obscure but useful smelt interactions.
--
-- The prompt shows one tip until the next turn, starting with the tips read
-- the fewest times. A tip read `MAX_READS` times, across all sessions, retires
-- from the prompt; `/tip` still shows it.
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

-- How long a tip stays up before it counts as read.
local READ_MS = 3000
local MAX_READS = 2
local STATE_NAME = "tips"

-- The tip shown until the next turn, when it appeared (nil while hidden), and
-- whether this showing already counted as read.
local current_tip_id = nil
local shown_at = nil
local counted = false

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

-- Sessions run side by side, so read the counts from disk each time instead of
-- keeping a copy that would overwrite what another session saved.
local function load_reads()
  return __smelt_internal.state.__load(STATE_NAME)
end

-- The least read tip that has not retired. Ties go to the first registered.
local function pick_tip()
  local reads = load_reads()
  local best, best_reads = nil, MAX_READS
  for _, tip in ipairs(prompt_tips) do
    local count = reads[tip.id] or 0
    if count < best_reads and tip_visible(tip) then
      local resolved = resolve_tip(tip)
      if resolved then best, best_reads = resolved, count end
    end
  end
  return best
end

local function current_tip()
  local tip = prompt_tips[prompt_by_id[current_tip_id]]
  return tip and tip_visible(tip) and resolve_tip(tip) or nil
end

-- The tip for the prompt to show now, or nil when tips are off or all retired.
function M._prompt_tip()
  if not tips_enabled() then return nil end
  local tip = current_tip_id and current_tip()
  if not tip then
    tip = pick_tip()
    current_tip_id, shown_at, counted = tip and tip.id, nil, false
  end
  if tip and not shown_at then shown_at = smelt.time.monotonic_ms() end
  return tip
end

-- The prompt stopped showing its tip. It counts as read when it was up long
-- enough and the terminal has focus, so turns that start while the user is away
-- do not use tips up.
function M._prompt_tip_hidden()
  if not shown_at then return end
  local elapsed = smelt.time.monotonic_ms() - shown_at
  shown_at = nil
  if counted or elapsed < READ_MS or not app_focused() then return end
  counted = true
  local reads = load_reads()
  reads[current_tip_id] = (reads[current_tip_id] or 0) + 1
  local ok, err = pcall(__smelt_internal.state.__save, STATE_NAME, reads)
  if not ok then smelt.log.warn("tips.save_failed", { error = tostring(err) }) end
end

smelt.events.on("turn_start", function()
  M._prompt_tip_hidden()
  current_tip_id = nil
end)

smelt.events.on("unload", M._prompt_tip_hidden)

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

-- Show a tip about an opt-in plugin only until the user enables it.
local function plugin_off(name)
  return function() return package.loaded["smelt.plugins." .. name] == nil end
end

-- From everyday basics to advanced: new users meet the tips in this order. Keep
-- each to one idea that fits an 80-column terminal, and leave out keys that a
-- dialog already shows.
for _, tip in ipairs({
  {
    id = "steer.response",
    action = "steer",
    text = "steer the current response without waiting for it",
  },
  {
    id = "enter.queue",
    action = "submit",
    text = "while the agent works, queue a message for the next turn",
  },
  {
    id = "customize.ask",
    text = "ask smelt to change its theme, its keys or how much it shows",
  },
  {
    id = "esc.esc.cancel",
    key = "esc esc",
    text = "cancel the running turn",
  },
  {
    id = "newline.insert",
    action = "newline",
    text = "insert a newline without sending",
  },
  {
    id = "commands.resume",
    key = "/resume",
    text = "pick up an earlier session",
  },
  {
    id = "commands.diff",
    key = "/diff",
    text = "review changes, stage files and browse commits",
  },
  {
    id = "esc.esc.rewind",
    key = "esc esc",
    text = "while the agent is idle, rewind to an earlier turn",
  },
  {
    id = "mode.cycle",
    key = "shift+tab",
    text = "switch the agent mode",
  },
  {
    id = "commands.model",
    key = "/model",
    text = "switch models",
  },
  {
    id = "commands.files",
    key = "/files",
    text = "find a file and open it in your editor",
  },
  {
    id = "reasoning.cycle",
    key = "ctrl+t",
    text = "change the reasoning effort",
  },
  {
    id = "history.search",
    key = "ctrl+r",
    text = "search your prompt history",
    when = "vim_disabled",
  },
  {
    id = "paste.image",
    action = "paste_image",
    text = "paste an image from the clipboard",
    -- The key is cmd+v, which other platforms leave to the desktop.
    when = function() return smelt.os.platform() == "macos" end,
  },
  {
    id = "path.complete",
    key = "tab",
    text = "complete a file path, like in a shell",
  },
  {
    id = "commands.copy",
    key = "/copy 3",
    text = "copy the last 3 messages",
  },
  {
    id = "commands.search",
    key = "/search",
    text = "search file contents with a live preview",
  },
  {
    id = "commands.theme",
    key = "/theme",
    text = "preview and switch themes",
  },
  {
    id = "commands.usage",
    key = "/usage",
    text = "check session cost and provider limits",
  },
  {
    id = "commands.context",
    key = "/context",
    text = "see what fills the context window",
  },
  {
    id = "transcript.open.action",
    key = "ctrl+click",
    text = "open a link or file path in the transcript",
  },
  {
    id = "queue.send_now",
    action = "submit",
    text = "with a message queued, press again to steer, once more to send it now",
  },
  {
    id = "esc.unqueue",
    key = "esc",
    text = "bring queued messages back into the prompt to edit them",
  },
  {
    id = "editor.external",
    action = "edit_in_editor",
    text = "write the prompt in $EDITOR",
  },
  {
    id = "stash.input",
    action = "stash",
    text = "set your draft aside, then bring it back later",
  },
  {
    id = "commands.btw",
    key = "/btw",
    text = "ask a side question without steering the main turn",
  },
  {
    id = "process.detach",
    key = "ctrl+g",
    text = "move running commands to the background",
  },
  {
    id = "commands.ps",
    key = "/ps",
    text = "see background commands and their output",
  },
  {
    id = "commands.notify",
    key = "/notify",
    text = "get a terminal notification when this turn finishes",
  },
  {
    id = "pane.focus",
    key = "ctrl+w w",
    text = "switch between the prompt and the transcript",
  },
  {
    id = "transcript.search",
    key = "/ and ?",
    text = "in the transcript, search forward or backward",
  },
  {
    id = "transcript.fold",
    key = "enter",
    text = "in the transcript, fold or unfold a block",
  },
  {
    id = "transcript.output",
    key = "O",
    text = "in the transcript, open a block's full output",
  },
  {
    id = "transcript.image",
    key = "enter",
    text = "in the transcript, open an image full screen",
  },
  {
    id = "prompt.image",
    key = "ctrl+click",
    text = "on an image in the prompt, view it full screen",
  },
  {
    id = "transcript.messages",
    key = "alt+shift+up/down",
    text = "jump between your messages",
  },
  {
    id = "transcript.bottom",
    key = "ctrl+end",
    text = "jump the transcript back to the latest output",
  },
  {
    id = "prompt.resize",
    text = "drag the bar above the prompt to resize it, double-click to reset",
  },
  {
    id = "commands.fork",
    key = "/fork",
    text = "try another direction in a copy of this session",
  },
  {
    id = "commands.reflect",
    key = "/reflect",
    text = "have the agent rethink its recent changes",
  },
  {
    id = "commands.simplify",
    key = "/simplify",
    text = "have the agent clean up the changed code",
  },
  {
    id = "commands.handoff",
    key = "/handoff",
    text = "write a summary for another agent to continue from",
  },
  {
    id = "enter.empty",
    action = "submit",
    text = "on an empty prompt, send the next queued message now",
  },
  {
    id = "commands.worktree",
    key = "/worktree",
    text = "work in a separate git checkout",
  },
  {
    id = "commands.workspace",
    key = "/workspace",
    text = "work across several projects in one session",
  },
  {
    id = "plugin.which_key",
    text = "ask smelt to enable the which_key plugin to see a chord's next keys",
    when = plugin_off("which_key"),
  },
  {
    id = "plugin.goal",
    text = "ask smelt to enable the goal plugin to work toward a goal across turns",
    when = plugin_off("goal"),
  },
  {
    id = "plugin.lsp",
    text = "ask smelt to enable the lsp plugin for code navigation and renames",
    when = plugin_off("lsp"),
  },
  {
    id = "vim.history",
    key = "ctrl+j/k",
    text = "in vim normal mode, browse your prompt history",
    when = "vim_enabled",
  },
  {
    id = "vim.visual.submit",
    key = "enter",
    text = "in vim visual mode, send only the selected text",
    when = "vim_enabled",
  },
}) do
  smelt.tips.register(tip)
end

-- Tips close the banner, after lines about the build.
smelt.banner.source("tips", M._banner_lines, { order = 100 })

return M
