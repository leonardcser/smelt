-- The prompt's suggestion: one edit that a plugin proposes and the user
-- accepts, partly accepts or dismisses. smelt draws it over the prompt as an
-- inline diff and owns its keys, so every suggester looks and behaves the
-- same and none of them fights the others for Tab.
--
-- The `prompt_suggestion` signal is true while a suggestion that still
-- applies is shown; the completer leaves Tab to it then.

local NS = smelt.ns("smelt.suggestion")
local STYLES = {
  ghost = "GhostText",
  delete = { hl_group = "SmeltDiffDeleteInlineBg", crossedout = true },
  insert = "SmeltDiffAddInlineBg",
}

smelt.signal.new("prompt_suggestion", false)

--- The prompt after an edit.
---@class smelt.prompt.Target
---@field text string The entire prompt.
---@field cursor? integer Byte offset in `text`. Defaults to its end.

--- A suggestion for `smelt.prompt.suggest`.
---@class smelt.prompt.Suggestion
---@field text string The entire prompt text after accepting.
---@field cursor? integer Byte offset in the resulting text. Defaults to its end.
---@field partial? smelt.prompt.Target|(fun(before: string, after: string): smelt.prompt.Target?) What Ctrl+Right accepts, which is left alone without it. A function gets `text` split at the prompt cursor. For inline completers it runs again as the user types into the suggestion, which stays acceptable meanwhile.
---@field on_end? fun(reason: "accept"|"partial"|"dismiss"|"replaced") Called once the suggestion stops showing, other than through its `Reg`: after an accept or a partial accept applied its edit, when the user dismissed it, or when another suggestion replaced it.

local shown, pending

local function cancel_pending()
  if not pending then return end
  local task = pending.task
  pending = nil
  task:remove()
end

local function check_target(target, name)
  assert(type(target) == "table", "smelt.prompt.suggest: " .. name .. " must be a table")
  assert(type(target.text) == "string", "smelt.prompt.suggest: " .. name .. ".text must be a string")
  assert(target.cursor == nil or math.type(target.cursor) == "integer",
    "smelt.prompt.suggest: " .. name .. ".cursor must be an integer")
end

-- What a partial accept takes while the prompt cursor is at `at`.
local function partial_at(spec, at)
  local partial = spec.partial
  if type(partial) == "function" then partial = partial(spec.text:sub(1, at), spec.text:sub(at + 1)) end
  if partial == nil then return end
  check_target(partial, "partial")
  return { text = partial.text, cursor = partial.cursor }
end

-- Return only the bytes inserted at the cursor, if nothing else changed.
local function insertion_at(old, at, text)
  local stop = at + #text - #old
  if stop > at and text:sub(1, at) == old:sub(1, at) and text:sub(stop + 1) == old:sub(at + 1) then
    return text:sub(at + 1, stop)
  end
end

-- Prefer the cursor over a word match later in the suggestion. For example,
-- in "a" -> "add a", the typed letter belongs to "add", not the final "a".
local function insertion_runs(text, at, added)
  return {
    { op = "keep", text = text:sub(1, at) },
    { op = "insert", text = added },
    { op = "keep", text = text:sub(at + 1) },
  }
end

local function suggestion_runs(text, at, target)
  local added = insertion_at(text, at, target)
  if added then return insertion_runs(text, at, added) end

  -- Other edits may accompany the completion. Resolve the same ambiguity
  -- just within the kept run at the cursor and its adjacent insertions.
  local runs = smelt.text.diff(text, target)
  for i, run in ipairs(runs) do
    if run.op ~= "insert" then
      if at <= #run.text then
        local left, right = runs[i - 1], runs[i + 1]
        if run.op ~= "keep" or not left or left.op ~= "insert" then break end
        local after = right and right.op == "insert" and right.text or ""
        added = insertion_at(run.text, at, left.text .. run.text .. after)
        if not added then break end
        if after == "" then table.insert(runs, i + 1, run) end
        runs[i - 1], runs[i], runs[i + 1] = table.unpack(insertion_runs(run.text, at, added))
        break
      end
      at = at - #run.text
    end
  end
  return runs
end

-- When typing into an insertion, the typed prefix now occupies real cells.
-- Leave the other runs in place and draw only the suffix at the new cursor.
local function draw(runs, at, typed)
  local only_inserts, offset, matched = true, 0, nil
  for _, run in ipairs(runs) do
    if run.op == "insert" then
      if offset == at and run.text:sub(1, #typed) == typed then matched = run end
    else
      if run.op == "delete" then only_inserts = false end
      offset = offset + #run.text
    end
  end
  if typed and not matched then return end
  offset = 0
  for _, run in ipairs(runs) do
    if run.op == "insert" then
      local text = run.text
      if run == matched then
        offset = offset + #typed
        text = text:sub(#typed + 1)
      end
      if text ~= "" then
        smelt.prompt.mark(NS, offset, {
          virt_text = text,
          style = only_inserts and STYLES.ghost or STYLES.insert,
        })
      end
    else
      if run.op == "delete" then
        smelt.prompt.mark(NS, offset, { ["end"] = offset + #run.text, style = STYLES.delete })
      end
      offset = offset + #run.text
    end
  end
end

-- The changes that turn the prompt into what `runs` draw: one per stretch
-- of deleted and inserted text, so what is drawn kept, such as an
-- attachment, stays.
local function changes_of(runs)
  local changes, offset, change = {}, 0, nil
  for _, run in ipairs(runs) do
    if run.op == "keep" then
      offset = offset + #run.text
      change = nil
    else
      if not change then
        change = { start = offset, ["end"] = offset, text = "" }
        changes[#changes + 1] = change
      end
      if run.op == "delete" then
        offset = offset + #run.text
        change["end"] = offset
      else
        change.text = change.text .. run.text
      end
    end
  end
  return changes
end

-- Whether the suggestion shown still applies: the prompt and its cursor
-- are as it was made for.
local function current()
  return shown ~= nil and smelt.prompt.text() == shown.text and smelt.prompt.cursor() == shown.cursor
end

local function hide(reason)
  local ended = shown
  shown = nil
  smelt.prompt.clear_ns(NS)
  smelt.signal.set("prompt_suggestion", false)
  if reason and ended.on_end then ended.on_end(reason) end
end

local function show(spec, owner)
  check_target(spec, "spec")
  local text, cursor = smelt.prompt.text(), smelt.prompt.cursor()
  local partial = partial_at(spec, cursor)
  cancel_pending()
  local runs = suggestion_runs(text, cursor, spec.text)
  local this = {
    text = text, cursor = cursor,
    runs = runs, target_cursor = spec.cursor or #spec.text,
    partial = partial,
    on_end = spec.on_end, owner = owner,
  }
  if owner and cursor == #text and spec.text:sub(1, cursor) == text then
    this.target = spec.text
    this.anchor = cursor
    this.rebase = type(spec.partial) == "function" and spec or nil
  end
  local replaced = shown
  smelt.prompt.clear_ns(NS)
  draw(runs)
  shown = this
  smelt.signal.set("prompt_suggestion", true)
  if replaced and replaced.on_end then replaced.on_end("replaced") end
  return this
end

--- Show the diff from the current prompt to `spec.text`, replacing the
--- previous suggestion. Typing into ghost text shortens the preview immediately;
--- other edits hide it. A changed prompt or cursor leaves Tab to the completer
--- until the provider updates the suggestion.
--- Returns a `Reg` whose `:remove()` removes only this suggestion.
---@type fun(spec: smelt.prompt.Suggestion): smelt.Reg
function smelt.prompt.suggest(spec)
  local this = show(__smelt_internal.options("smelt.prompt.Suggestion", spec))
  return smelt.reg.new(function()
    if shown == this then hide() end
  end)
end

--- Accept the suggestion or its explicit `partial` target as one undo step,
--- then call `on_end`. Returns false if the target is unavailable or the
--- prompt or its cursor changed since the suggestion was shown.
---@type fun(partial: boolean?): boolean
function smelt.prompt.accept_suggestion(partial)
  if not current() then return false end
  local runs, cursor, on_end = shown.runs, shown.target_cursor, shown.on_end
  if partial then
    local target = shown.partial
    if not target then return false end
    runs = suggestion_runs(shown.text, shown.cursor, target.text)
    cursor = target.cursor or #target.text
  end
  hide()
  smelt.prompt.replace_ranges(changes_of(runs))
  smelt.prompt.set_cursor(cursor)
  if on_end then on_end(partial and "partial" or "accept") end
  return true
end

--- Remove the suggestion shown and call its `on_end`. Returns false
--- when none is shown.
---@type fun(): boolean
function smelt.prompt.dismiss_suggestion()
  cancel_pending()
  if not shown then return false end
  hide("dismiss")
  return true
end

function __smelt_internal.prompt.clear_inline(owner, reason)
  if pending and (not owner or pending.owner == owner) then cancel_pending() end
  if shown and shown.owner and (not owner or shown.owner == owner) then
    hide(not owner and "dismiss" or reason)
  end
end

-- Keep a typed-through preview until the next provider replies.
function __smelt_internal.prompt.search_inline(providers)
  cancel_pending()
  local mode = smelt.vim.mode()
  if current() or (mode and mode ~= "insert") then return end
  local text, cursor = smelt.prompt.text(), smelt.prompt.cursor()
  local search = {}
  pending = search
  search.task = smelt.spawn(function()
    for _, provider in ipairs(providers) do
      if provider.inline then
        search.owner = provider
        local result = provider.inline(text, cursor)
        if pending ~= search then return end
        if smelt.prompt.text() ~= text or smelt.prompt.cursor() ~= cursor then break end
        if result then
          pending = nil
          show(result, provider)
          return
        end
      end
    end
    pending = nil
    if shown and shown.owner then hide("dismiss") end
  end)
end

local function refresh()
  if not shown then return end
  local active = current()
  if smelt.signal.get("prompt_suggestion") ~= active then smelt.signal.set("prompt_suggestion", active) end
end

-- Keep the target fixed as bytes move between the prompt and the ghost.
-- Backspacing past the confirmed prefix needs a new answer, but the old
-- target can still be drawn while that answer is pending.
smelt.prompt.win:on("text_changed", function()
  if not shown then return end
  local old, at, text = shown.text, shown.cursor, smelt.prompt.text()
  smelt.prompt.clear_ns(NS)
  local target = shown.target
  if text == old then
    draw(shown.runs)
  elseif target and text ~= "" and #text < #target and smelt.prompt.cursor() == #text
      and target:sub(1, #text) == text then
    local suffix = target:sub(#text + 1)
    local runs = insertion_runs(text, #text, suffix)
    -- Only sources that can recompute partial acceptance can keep Tab live
    -- without asking the provider again. Other previews stay display-only.
    if shown.rebase and #text >= shown.anchor then
      shown.text, shown.cursor, shown.runs = text, #text, runs
      shown.partial = partial_at(shown.rebase, #text)
    end
    draw(runs)
  else
    local typed = insertion_at(old, at, text)
    if typed then draw(shown.runs, at, typed) end
  end
  refresh()
end)
smelt.prompt.win:on("cursor_moved", refresh)
smelt.signal.on("session_epoch", smelt.prompt.dismiss_suggestion)

smelt.keymap.set("i", "<Tab>", function() return smelt.prompt.accept_suggestion() end,
  { scope = "prompt", description = "Accept the suggestion" })
smelt.keymap.set("i", "<C-Right>", function() return smelt.prompt.accept_suggestion(true) end,
  { scope = "prompt", description = "Accept the next part of the suggestion" })
smelt.keymap.set("i", "<Esc>", function()
  smelt.prompt.dismiss_suggestion()
  return false
end, { scope = "prompt", description = "Dismiss the suggestion" })

-- With Vim, Esc in Insert mode belongs to Vim, and leaving Insert mode
-- dismisses: a suggestion is for the text being typed.
smelt.signal.on("vim_mode", function()
  local mode = smelt.vim.mode()
  if mode ~= nil and mode ~= "insert" then smelt.prompt.dismiss_suggestion() end
end)

return {}
