-- Prompt-docked auto-completer engine.
--
-- One singleton orchestrator owns the prompt's `text_changed` subscription.
-- `smelt.prompt.CompleterSpec` and `smelt.prompt.InlineCompleterSpec` below
-- describe what providers declare.
--
-- Modality lock (`smelt.prompt.acquire`) blocks the orchestrator from
-- auto-opening while another widget owns the prompt. The lock is released
-- via the returned `Reg`; when the last lock drops, the orchestrator
-- re-runs detect on the current prompt state so accept handlers that
-- chain (e.g. slash → arg) land correctly without an extra keystroke.

local M = {}

local registry = {}            -- registered picker specs in declaration order
local inline_groups = {}       -- each registration reserves one position
local inline = {}              -- immutable provider order for in-flight searches
local extensions = {}          -- named matches providers, in registration order
local current = nil            -- active picker and its completion query
local settled = nil           -- provider closed by the user, kept closed until the text changes
local pending_open = nil       -- delayed initial open while an async provider is searching
local lock_count = 0
local manual_tab_reg = nil     -- Tab binding while a manual completer is available and closed
local refilter

local time = smelt.perf.time

-- ── Helpers ─────────────────────────────────────────────────────────────

local function bind_manual_tab()
  if manual_tab_reg then return end
  manual_tab_reg = smelt.prompt.win:key("tab", function() M._tab() end)
end

local function clear_manual_tab_binding()
  if not manual_tab_reg then return end
  manual_tab_reg:remove()
  manual_tab_reg = nil
end

-- ── Modality lock ───────────────────────────────────────────────────────

-- Take a modality lock on the prompt area so completers/pickers don't
-- pop while the caller owns the screen. Returns a `Reg` whose
-- `:remove()` releases the lock; the last release re-runs the
-- recompute pass. Idempotent - multiple acquirers stack.
---@type fun(): smelt.Reg
function smelt.prompt.acquire()
  clear_manual_tab_binding()
  lock_count = lock_count + 1
  __smelt_internal.prompt.clear_inline()
  return smelt.reg.new(function()
    lock_count = lock_count - 1
    -- A completer releasing its own lock must not refilter the closing view.
    if lock_count == 0 and not current then M._recompute() end
  end)
end

-- True while at least one `smelt.prompt.acquire()` lock is outstanding.
-- Plugins read this to skip non-blocking work that would race the
-- modal owner.
---@type fun(): boolean
function smelt.prompt.is_modal()
  return lock_count > 0
end

--- True when neither a dialog nor a plugin holding `prompt.acquire()` owns the prompt.
--- Check `prompt.is_empty()` separately if an existing draft should be left alone.
---@type fun(): boolean
function smelt.prompt.is_available()
  return not smelt.prompt.is_modal() and not __smelt_internal.prompt.__dialog_open()
end

local provider = require("smelt.widgets.provider_rows")

-- Selection tracks a stable item only across refreshes for the same active
-- query. Any prompt/query edit snaps back to row 1, which is the best match
-- and renders closest to the prompt in prompt-docked pickers.
local function filter_key(spec, anchor, text, cpos)
  if spec.query then return tostring(spec.query(text, anchor, cpos)) end
  return tostring(anchor) .. "\0" .. tostring(cpos) .. "\0" .. text
end

local function extend_result(spec, result, extras, query)
  local rows = result.items or result
  local copy = table.move(rows, 1, #rows, 1, {})
  if extras then
    local key = spec.item_key or provider.item_key
    local seen = {}
    for _, item in ipairs(rows) do seen[key(item) or item] = true end
    for _, items in ipairs(extras) do
      for _, item in ipairs(items) do
        if #copy >= (spec.limit or 200) then break end
        local id = key(item) or item
        if not seen[id] then copy[#copy + 1], seen[id] = item, true end
      end
    end
  end
  for _, ext in ipairs(extensions[spec.name]) do
    if ext.rank then ext.rank(copy, query) end
  end
  if not result.items then return copy end
  local out = { items = copy }
  for k, v in pairs(result) do if k ~= "items" then out[k] = v end end
  return out
end

local function candidate_rows(match, text, show_message)
  local spec, anchor, cpos = match.spec, match.anchor, match.cpos
  if spec.matches then
    local result = spec.matches(anchor, text, cpos, spec.limit or 200, match.context) or {}
    local key = filter_key(spec, anchor, text, cpos)
    if extensions[spec.name] then
      local query = spec.query and key or text:sub(anchor + 1, cpos)
      result = extend_result(spec, result, match.extras, query)
    end
    local rows, normalized = provider.normalize(result, { show_message = show_message })
    return rows, nil, normalized, key
  end
  local filter = provider.filter(spec.items(anchor, text, cpos) or {})
  local query = spec.query(text, anchor, cpos)
  local page = filter(query)
  return page.items, filter, page, tostring(query)
end

-- The text each `input` reads, and the offset it starts at. No text means
-- the completer does not apply.
local INPUTS = {
  prompt = smelt.prompt.text,
  token = __smelt_internal.prompt.__token,
  command = __smelt_internal.prompt.__command_text,
}

-- A match always carries absolute offsets and the rows that triggered it,
-- including on refresh.
local function detect(spec, cpos)
  local input, start = INPUTS[spec.input or "prompt"]()
  if not input then return end
  start = start or 0
  local anchor, extras, context
  if spec.manual and extensions[spec.name] then
    local before = input:sub(1, cpos - start)
    for _, ext in ipairs(extensions[spec.name]) do
      local extra = ext.candidates and ext.candidates(before)
      if extra and extra.items[1] and #extra.prefix > 0 and before:sub(-#extra.prefix) == extra.prefix then
        -- Only merge rows replacing the same bytes as the first contribution.
        local at = cpos - #extra.prefix
        anchor = anchor or at
        if at == anchor then
          extras = extras or {}
          extras[#extras + 1] = extra.items
        end
      end
    end
  end
  if not anchor then
    anchor, context = spec.detect(input, cpos - start)
    if not anchor then return end
    anchor = start + anchor
  end
  return { spec = spec, anchor = anchor, cpos = cpos, extras = extras, context = context }
end

local function detect_any(cpos, mode)
  for _, spec in ipairs(registry) do
    if (mode == "manual" and spec.manual) or (mode == "auto" and spec.auto ~= false) then
      local match = detect(spec, cpos)
      if match then return match end
    end
  end
end

local function cancel_pending_open()
  if not pending_open then return end
  if pending_open.reg then pending_open.reg:remove() end
  pending_open = nil
end

local function close_current()
  cancel_pending_open()
  if not current then return end
  current.controller:close()
  current = nil
end

-- Recomputing the same text must not reopen a picker the user is done with.
local function settle(spec)
  if spec.auto ~= false then settled = { spec = spec, text = smelt.prompt.text() } end
end

local function dismiss_current()
  if current then settle(current.spec) end
  close_current()
end

local function accept_item(match, item, action)
  if not item or item._synthetic then return end
  close_current()
  local spec = match.spec
  local ok, err = pcall(spec.accept, item, match.anchor, action, match.context)
  if not ok then return smelt.notify.error("completer accept: " .. tostring(err)) end
  settle(spec)
end

local function activate_current(match, rows, filter, result, query_key)
  local spec = match.spec
  cancel_pending_open()
  local controller = __smelt_internal.picker.controller({ on_dismiss = dismiss_current, on_select = spec.on_select })
  local view = provider.open(controller, spec, rows, result, refilter)
  local self = {
    spec = spec, controller = controller, view = view,
    text = smelt.prompt.text(), match = match, filter = filter,
  }
  current = self
  controller._sync = function()
    if self.text ~= smelt.prompt.text() then refilter() end
  end
  view:bind(query_key, function(action, item) accept_item(self.match, item, action) end)
end

local function schedule_pending_open(spec, anchor)
  if not smelt.timer then return end
  if pending_open and pending_open.spec == spec and pending_open.anchor == anchor then return end
  cancel_pending_open()

  local reg = provider.wait(spec, function(show_message)
    if current then return cancel_pending_open() end
    if lock_count > 0 then return end

    local cpos = smelt.prompt.cursor()
    local match = detect(spec, cpos)
    if not match or match.anchor ~= anchor then return cancel_pending_open() end
    local rows, filter, result, query_key = candidate_rows(match, smelt.prompt.text(), show_message)
    if #rows > 0 then
      activate_current(match, rows, filter, result, query_key)
    elseif not provider.is_loading(result) then
      cancel_pending_open()
    end
  end)
  pending_open = { spec = spec, anchor = anchor, reg = reg }
  __smelt_internal.prompt.clear_inline()
end

local function open_for(match, manual)
  local spec, anchor = match.spec, match.anchor
  local view, filter, result, query_key = candidate_rows(match, smelt.prompt.text(), false)
  if manual and #view == 1 and spec.accept_single ~= false and not view[1]._synthetic then
    accept_item(match, view[1], "tab")
  elseif #view > 0 then
    activate_current(match, view, filter, result, query_key)
  elseif provider.is_loading(result) then
    schedule_pending_open(spec, anchor)
  end
end

local function refilter_body()
  local cur = current
  if not cur then return end
  local cpos = smelt.prompt.cursor()
  local match = detect(cur.spec, cpos)
  if not match or match.anchor ~= cur.match.anchor then
    close_current()
    M._recompute()
    return
  end
  local text = smelt.prompt.text()
  cur.text, cur.match = text, match
  local rows, result, key
  if cur.spec.matches then
    local _
    rows, _, result, key = candidate_rows(match, text, true)
  else
    local query = cur.spec.query(text, match.anchor, cpos)
    result, key = cur.filter(query), tostring(query)
    rows = result.items
  end
  if #rows == 0 and not provider.is_loading(result) then
    local submit = cur.view:waiting(key) == "enter"
    close_current()
    if submit then smelt.prompt.submit() end
    return
  end
  cur.view:update(rows, result, key)
end

function refilter()
  return time("completer:refilter", refilter_body)
end

-- ── Orchestrator API ────────────────────────────────────────────────────

-- Refresh the open picker or the Tab binding. Never opens a picker, so
-- background updates can call it at any time.
local function refresh()
  if current then
    clear_manual_tab_binding()
    refilter()
    return
  end
  -- A shown suggestion takes Tab before a manual completion.
  if lock_count == 0 and not smelt.signal.get("prompt_suggestion")
    and detect_any(smelt.prompt.cursor(), "manual") then
    bind_manual_tab()
  else
    clear_manual_tab_binding()
  end
end

-- Open the first registered completer that matches, or refresh when none does.
-- Called by `text_changed` and by `acquire` release.
local function recompute_body()
  if not current and lock_count == 0 then
    if settled and settled.text ~= smelt.prompt.text() then settled = nil end
    local match = detect_any(smelt.prompt.cursor(), "auto")
    if match and not (settled and settled.spec == match.spec) then
      clear_manual_tab_binding()
      open_for(match, false)
      return
    end
  end
  refresh()
end

function M._recompute()
  return time("completer:recompute", recompute_body)
end

local function manual_tab_body()
  if current then
    accept_item(current.match, current.controller:selected(), "tab")
    return
  end
  if lock_count > 0 then return end
  local match = detect_any(smelt.prompt.cursor(), "manual")
  if match then open_for(match, true) else clear_manual_tab_binding() end
end

function M._tab()
  return time("completer:tab", manual_tab_body)
end

-- Attach the listeners only inside an active terminal UI scope.
if __smelt_internal.__ui_host_available() then
  smelt.prompt.win:on("text_changed", function()
    M._recompute()
    if inline[1] and lock_count == 0 and not pending_open then
      __smelt_internal.prompt.search_inline(inline)
    end
  end)
  smelt.signal.on("prompt_suggestion", refresh)
end

--- A completer whose candidates open as a picker. Give `items` for a full set
--- that smelt ranks by `query`, or `matches` for rows already filtered and ranked.
---@class smelt.prompt.CompleterSpec
---@field name? string Lets `smelt.prompt.extend_completer` target this provider.
---@field input? "prompt"|"token"|"command" What `detect` reads. `token` is the word around the cursor, and `command` is the prompt while it starts with `/`; both spare long prompts a copy per keystroke. Defaults to `prompt`.
---@field detect fun(text: string, cpos: integer): integer?, any? Return the 0-based byte offset where the completed text starts, or nil when the completer does not apply. Both offsets count from the start of `text`. A second value is passed on to `matches` and `accept` as `context`.
---@field items? fun(anchor: integer, text: string, cpos: integer): table[] Build the full candidate set.
---@field matches? fun(anchor: integer, text: string, cpos: integer, limit: integer, context?: any): table[]|smelt.picker.Page Return ranked rows, or a page for loading, empty or error states.
---@field query? fun(text: string, anchor: integer, cpos: integer): string Text to rank `items` by, which require it. With `matches`, tells user edits from provider refreshes.
---@field accept fun(item: table, anchor: integer, action: string, context?: any) Splice the accepted candidate into the prompt.
---@field item_key? fun(item: table): string Stable identity for merging contributions and keeping the selection across refreshes. Defaults to the picker row identity.
---@field manual? boolean Whether Tab can open this completer when no picker is active.
---@field auto? boolean Set false to keep typing from opening this completer.
---@field accept_single? boolean Set false to keep a manual Tab picker open when there is exactly one match.
---@field on_select? fun(item: table) Runs on every move of the selection.
---@field render? fun(item: table): string|smelt.picker.Item Format a display row without changing the candidate passed to selection and acceptance callbacks. Not called for loading or error rows.
---@field prefix? string Text before the label of every row, such as `/`.
---@field limit? integer Maximum rows requested from `matches`.
---@field poll_ms? integer Refresh interval while `matches` returns an unfinished page.
---@field loading_delay_ms? integer Delay before showing an initial loading row when there are no stale rows to keep.
---@field loading_poll_ms? integer Quiet polling interval before the initial loading row appears.

--- On edits outside a picker, smelt tries providers in registration order.
---@class smelt.prompt.InlineCompleterSpec
---@field inline fun(text: string, cpos: integer): smelt.prompt.Suggestion? Receives the prompt and zero-based byte cursor. May yield. Return nil to try the next provider.
---@field attach? fun(invalidate: fun()): smelt.Reg? Called once per UI registration. Call invalidate after changing candidates. The returned registration is removed with the provider.

local function detach(providers)
  for _, provider in ipairs(providers) do
    provider.inline = nil -- Skip this registration in any in-flight snapshot.
    if provider.reg then provider.reg:remove() end
    if __smelt_internal.__ui_host_available() then __smelt_internal.prompt.clear_inline(provider) end
  end
end

local function attach(spec)
  if type(spec) == "function" then spec = { inline = spec } end
  spec = __smelt_internal.options("smelt.prompt.InlineCompleterSpec", spec)
  local provider = { inline = spec.inline }
  if spec.attach and __smelt_internal.__ui_host_available() then
    provider.reg = spec.attach(function()
      if not provider.inline then return end
      __smelt_internal.prompt.clear_inline(provider, "dismiss")
      refresh()
    end)
  end
  return provider
end

-- Snapshot on registration changes rather than on each keystroke.
local function rebuild_inline()
  local ordered = {}
  for _, slot in ipairs(inline_groups) do
    table.move(slot.providers, 1, #slot.providers, #ordered + 1, ordered)
  end
  inline = ordered
end

local function register_inline(providers)
  local slot = { providers = providers }
  inline_groups[#inline_groups + 1] = slot
  rebuild_inline()
  local reg = smelt.reg.new(function()
    for i, entry in ipairs(inline_groups) do
      if entry == slot then table.remove(inline_groups, i); break end
    end
    rebuild_inline()
    detach(slot.providers)
    slot.providers = nil
  end)
  return reg, slot
end

-- Replace a plugin's providers without changing its priority relative to other registrations.
function __smelt_internal.prompt.inline_group()
  local _, slot = register_inline({})
  return function(specs)
    assert(slot.providers, "inline group was removed")
    assert(type(specs) == "table", "expected a list of inline completers")
    local next_providers = {}
    for i, spec in ipairs(specs) do
      local ok, provider = pcall(attach, spec)
      if not ok then
        detach(next_providers)
        error(provider, 2)
      end
      next_providers[i] = provider
    end
    local previous = slot.providers
    slot.providers = next_providers
    rebuild_inline()
    detach(previous)
  end
end

local function register(providers, entry, on_remove)
  table.insert(providers, entry)
  return smelt.reg.new(function()
    for i, candidate in ipairs(providers) do
      if candidate == entry then
        table.remove(providers, i)
        on_remove()
        return true
      end
    end
    return false
  end)
end

--- Register a completer whose candidates open as a picker. Removing the
--- returned registration closes and detaches it.
---@type fun(spec: smelt.prompt.CompleterSpec): smelt.Reg
function smelt.prompt.register_completer(spec)
  spec = __smelt_internal.options("smelt.prompt.CompleterSpec", spec)
  assert((spec.items ~= nil) ~= (spec.matches ~= nil), "smelt.prompt.CompleterSpec: set either `items` or `matches`")
  assert(spec.query or not spec.items, "smelt.prompt.CompleterSpec: `items` needs `query`")
  return register(registry, spec, function()
    if pending_open and pending_open.spec == spec then cancel_pending_open() end
    if current and current.spec == spec then close_current() end
  end)
end

--- Register a completer that suggests text inline, after the cursor. A function
--- is short for `{ inline = fn }`. Removing the returned registration detaches it.
---@type fun(spec: smelt.prompt.InlineCompleterSpec|(fun(text: string, cpos: integer): smelt.prompt.Suggestion?)): smelt.Reg
function smelt.prompt.register_inline_completer(spec)
  local reg = register_inline({ attach(spec) })
  return reg
end

--- Contributions to a completer that uses `matches`. Set at least one.
---@class smelt.prompt.CompleterExtension
---@field candidates? fun(before: string): {prefix: string, items: table[]}? Manual providers only. Return the suffix to replace and literal rows. Bundled path completion supplies the current token before the cursor.
---@field rank? fun(items: table[], query: string) Reorder the merged list in place. Do not mutate the candidates.

--- Contribute to the completer called `name`, e.g. `path` for manual Tab or
--- `file` for workspace attachments. Contributions run before rankers, in
--- registration order. Removing the returned registration detaches it.
---@type fun(name: string, extension: smelt.prompt.CompleterExtension): smelt.Reg
function smelt.prompt.extend_completer(name, extension)
  assert(type(name) == "string" and name ~= "", "smelt.prompt.extend_completer: name must be a non-empty string")
  extension = __smelt_internal.options("smelt.prompt.CompleterExtension", extension)
  assert(extension.candidates or extension.rank, "smelt.prompt.CompleterExtension: set `candidates` or `rank`")
  local providers = extensions[name] or {}
  extensions[name] = providers
  return register(providers, extension, function()
    if #providers == 0 then extensions[name] = nil end
    if current and current.spec.name == name then refilter() end
  end)
end

return M
