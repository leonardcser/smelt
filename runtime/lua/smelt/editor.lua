-- The view of one file or draft: full screen (the page) or pinned beside
-- the conversation (the sidebar). `editor.documents` has what it shows.
local native = __smelt_internal.editor
local documents = require("smelt.editor.documents")
local Surface = require("smelt.surface")
local target = smelt.ui.declare("editor", { host = "overlay" })
local picker = smelt.ui.declare("recent_files", { host = "picker" })

---@class smelt.editor.Owner The view a file opens from, which stays beneath the page.
---@field close? fun() Close the owner: the file moves beside the conversation, or its lines go to the prompt.
---@field closed? fun() The file closed and the owner shows again.
---@field standalone? boolean The owner is the only UI, without a session.

---@class smelt.editor.File
---@field doc table What it shows: see `editor.documents`.
---@field owner? smelt.editor.Owner
---@field standalone? boolean The file is the only UI: smelt quits once it closes.
---@field attached boolean Whether a session can take it: pin it, or insert its lines in the prompt.
---@field conflict? boolean The file on disk is not the one shown.
local File = {}
File.__index = File

local M = {}
local page, pinned
local recent, positions = {}, {}

local function remember(path)
  for i, item in ipairs(recent) do
    if item == path then table.remove(recent, i); break end
  end
  table.insert(recent, 1, path)
  if #recent > 50 then positions[table.remove(recent)] = nil end
end

smelt.keymap.scope("file.view", {
  extends = "viewer", description = "File viewer",
  actions = { ex = "Run file command", edit = "Edit file", close = "Close file", external = "Open externally", pin = "Toggle sidebar",
    ask = "Insert selected lines in prompt" },
  keys = {
    { "n", "i", "edit" }, { "n", "q", "close" }, { "n", "o", "external" }, { "n", "p", "pin" },
    { "n", "a", "ask" }, { "v", "a", "ask" },
  },
})
smelt.keymap.scope("file.edit", {
  extends = "editor", description = "File editor",
  actions = { ex = "Run file command", save = "Save file", pin = "Toggle sidebar", ask = "Insert lines in prompt", close = "Close file",
    discard = "Discard edits and close" },
  keys = { { "i", "<CR>", "indented_newline" }, { "i", "<Tab>", "insert_tab" },
    { "", "<C-s>", "save" }, { "", "<M-p>", "pin" }, { "", "<M-a>", "ask" }, { "", "<M-q>", "close" },
    { "", "<M-D>", "discard" } },
})

local function fail(err)
  smelt.notify.error("editor: " .. tostring(err))
  return false
end

local function cancel(timer)
  if timer then timer:remove() end
end

-- Open the file in the application the system picks for it.
local function launch(path)
  local result = smelt.os.open_path(path)
  if result.opened then return true end
  return fail("cannot show a binary file (" .. (result.error or result.reason) .. ")")
end

local function external(path, opts)
  local ok, err = smelt.terminal.open_editor(path, { line = opts.line })
  if not ok then return fail(err) end
  return true
end

function File:dirty() return self.doc:dirty() end

--- Whether the file has the keyboard focus.
function File:focused() return self.win:focused() end

function File:status()
  local state = self.doc.editable and "edit" or "view"
  if self:dirty() then state = state .. " [+]" end
  if self.conflict then state = state .. " [changed on disk]" end
  return state
end

function File:refresh()
  if self.surface then self.surface:invalidate() end
  if self.header then self.header:buf():set_source(self.doc.label .. "  " .. self:status()) end
end

function File:save()
  cancel(self.pending)
  self.pending = nil
  local err = self.doc:save()
  self.conflict = err ~= nil and self.doc.editable and not self.doc:current()
  self:refresh()
  if err then return fail(err) end
  return true
end

function File:changed()
  self:refresh()
  if not self.doc.autosave then return end
  cancel(self.pending)
  self.pending = smelt.timer.after(300, function()
    self.pending = nil
    if self:dirty() then self:save() end
  end)
end

function File:position()
  return { line = self.win:cursor() or 1, column = self.doc:column(self.win) }
end

function File:jump(pos)
  local row = pos.line or 1
  self.win:reveal(row, { top_padding = 5, bottom_padding = 5 })
  if pos.column and pos.column > 1 then
    native.locate(self.win, row, self.doc:lines(row, row)[1] or "", pos.column)
  end
end

function File:reload(discard)
  if self:dirty() and not discard then
    self.conflict = not self.doc:current()
    self:refresh()
    return false
  end
  local pos = self:position()
  local err = self.doc:reload(self.win)
  self.conflict = err ~= nil
  self:refresh()
  if err then return fail(err) end
  self:jump(pos)
  return true
end

function File:watch()
  local path = self.doc.path
  local ok, watch = pcall(smelt.fs.watch, smelt.path.parent(path), function(event)
    if event.kind == "access" then return end
    for _, changed in ipairs(event.paths) do
      if smelt.path.resolve(changed) == path then
        cancel(self.check)
        self.check = smelt.timer.after(100, function()
          self.check = nil
          if not self.doc:current() then self:reload() end
        end)
        break
      end
    end
  end, { recursive = false })
  if ok then self.watch_handle = watch end
end

function File:release()
  if self.closed then return end
  self.closed = true
  cancel(self.check)
  cancel(self.watch_handle)
  cancel(self.pending)
  if self == page then page = nil end
  if self == pinned then pinned = nil end
  if self.owner and self.owner.closed then self.owner.closed() end
end

-- End the owner instead of returning to it.
function File:leave_owner()
  local owner = self.owner
  self.owner = nil
  if owner and owner.close then owner.close() end
end

function File:can_close(discard)
  if discard or not self:dirty() then return true end
  if self.doc.autosave then return self:save() end
  return fail("unsaved changes - Ctrl-S to save, Alt-Shift-D or :q! to discard")
end

function File:close(discard)
  if self.closed then return true end
  if not self:can_close(discard) then return false end
  local doc = self.doc
  if doc.path then
    local pos = self:position()
    pos.mode, pos.autosave, pos.label = doc.editable and "edit" or "view", doc.autosave, doc.label
    positions[doc.path] = pos
  end
  if self.panel then
    self.panel:remove()
    self.header:close()
    self.win:close()
  else
    self.overlay:close()
  end
  self:release()
  return true
end

function File:needs_session()
  if self.attached then return true end
  return fail(self.doc.path and "no session to use" or "finish the draft first")
end

function File:ask()
  if not self:needs_session() then return end
  local range = self.win:selection()
  local first = range and range.first or self.win:cursor() or 1
  local last = range and range.last or first
  local location = self.doc.label .. ":" .. first .. (last > first and ("-" .. last) or "")
  local text = location .. "\n```" .. (self.doc.lang or "") .. "\n"
    .. table.concat(self.doc:lines(first, last), "\n") .. "\n```\n"
  if self == page then
    if not self:can_close() then return end
    self:leave_owner()
    self:close()
  end
  local at = smelt.prompt.cursor()
  smelt.prompt.replace_range(at, at, (at > 0 and "\n" or "") .. text)
  smelt.prompt.win:focus()
end

function File:window()
  local editable = self.doc.editable
  local win = smelt.win.new(self.doc.buf, {
    surface = editable and "editable_text" or "readonly_text", wrap = false,
    vim_enabled = not editable or smelt.settings.vim, gutter = "line_numbers", scroll_past_end = true,
  })
  self.win = win
  self.doc:attach(win)
  local actions = {
    ex = function(ctx) return self:ex(ctx) end,
    close = function() self:close() end,
    pin = function() self:pin() end,
    ask = function() self:ask() end,
  }
  if editable then
    -- A saved draft goes back to whoever asked for it.
    actions.save = function() if self:save() and not self.doc.path then self:close() end end
    actions.discard = function() self:close(true) end
    win:on("text_changed", function() self:changed() end)
    win:scope("file.edit", actions)
  else
    actions.edit = function() self:edit() end
    actions.external = function() if external(self.doc.path, self:position()) then self:reload() end end
    win:scope("file.view", actions)
  end
  win:on("dismiss", function() self:close(); return true end)
  return win
end

function File:focus(pos, insert)
  self.win:focus()
  if smelt.settings.vim or not self.doc.editable then smelt.vim.set_mode(insert and "insert" or "normal") end
  if pos then self:jump(pos) end
end

function File:edit()
  local pos = self:position()
  local doc, err = documents.file(self.doc.path, { label = self.doc.label })
  if not doc then return fail(err) end
  local old = self.win
  self.doc = doc
  self:window()
  if self.surface then self.surface:set_layout(smelt.ui.leaf(self.win)) else smelt.ui.invalidate() end
  old:close()
  self:refresh()
  self:focus(pos, true)
  return self
end

function File:hints()
  local editable, attached = self.doc.editable, self.attached
  local out = editable and { { "ctrl+s", "save" } } or { { "i", "edit" }, { "/", "search" } }
  local function add(key, label) out[#out + 1] = { key, label } end
  if attached then
    add(editable and "alt+a" or "a", "ask")
    add(editable and "alt+p" or "p", "pin")
  end
  if not editable then add("o", "external") end
  add(editable and "alt+q" or "q", "close")
  if editable and not attached then add("alt+D", "discard") end
  return out
end

function File:show(side, pos, background)
  if not self.win then self:window() end
  if self.panel then
    self.panel:remove()
    self.header:close()
    self.panel, self.header, pinned = nil, nil, nil
  elseif self.surface then
    local surface = self.surface
    self.surface, self.overlay, page = nil, nil, nil
    surface:detach()
    self:leave_owner()
  end
  if side then
    pinned = self
    self.header = smelt.ui.text({ text = self.doc.label .. "  " .. self:status() })
    local split = smelt.ui.split("horizontal", { key = "editor", pane = "second", size = "45%", min_first = 30, min_second = 20 })
    self.panel = smelt.ui.source("screen", "body", function(ctx)
      local body = ctx.next()
      if ctx.data.term_w < 60 then return body end
      return split:layout(body, smelt.ui.vbox({
        { smelt.ui.leaf(self.header), height = 1 },
        { smelt.ui.leaf(self.win), height = "fill" },
      }))
    end)
  else
    page = self
    self.surface = Surface.new(target, self.standalone, {
      title = self.doc.label, context = function() return self:status() end,
      hints = function() return self:hints() end,
    })
    local surface = self.surface
    self.overlay = surface:overlay({ name = "smelt.editor", layout = smelt.ui.leaf(self.win),
      on_close = function() if self.surface == surface then self:release() end end })
  end
  if background then self:jump(pos) else self:focus(pos, false) end
end

function File:pin()
  if not self:needs_session() then return end
  if self.panel then
    if page and not page:close() then return end
    self:show(false)
  else
    if smelt.terminal.size().width < 60 then return fail("sidebar needs at least 60 columns") end
    if pinned and not pinned:close() then return end
    self:show(true)
    smelt.prompt.win:focus()
  end
end

-- The owner was cancelled and no longer waits for the file.
function File:abandon()
  self.owner = nil
  if not self:dirty() then self:close() end
end

local function file(doc, opts)
  local owner = opts.owner
  return setmetatable({
    doc = doc, owner = owner, standalone = opts.standalone,
    attached = doc.path ~= nil and not opts.standalone and not (owner and owner.standalone),
  }, File)
end

-- Open the file at `path` in the smelt of the session's machine.
local function open_there(path, opts)
  if opts.line then path = path .. ":" .. opts.line .. (opts.column and ":" .. opts.column or "") end
  return smelt.program.open({ "smelt", opts.mode == "edit" and "edit" or "open", path }, {
    title = path, keep = "failed", on_close = opts.owner and opts.owner.closed,
  })
end

-- Open the file at `path`, or focus it when it is open. `opts`: `line`,
-- `column`, `mode` ("view" or "edit"), `placement` ("right" pins it),
-- `focus` (false leaves the focus where it is), `label`, `autosave`, `owner`
-- and `standalone`. Returns the file, true when another application shows it,
-- or false.
function M.open(path, opts)
  opts = opts or {}
  if not path or path == "" then return fail("expected a file path") end
  if not smelt.frontend.on_session_machine() then return open_there(path, opts) end
  path = smelt.path.resolve(path)
  local owner = opts.owner or {}
  local in_external = not opts.mode and smelt.settings.editor.default == "external"
  local existing = page and page.doc.path == path and page or pinned and pinned.doc.path == path and pinned
  if existing and not in_external then
    if owner.close then owner.close() end
    if opts.focus == false then
      if opts.line then existing:jump(opts) end
      return existing
    end
    existing:focus(opts.line and opts or nil)
    if opts.mode == "edit" and not existing.doc.editable then return existing:edit() end
    return existing
  end
  local doc, err
  if opts.mode == "edit" then
    doc, err = documents.file(path, opts)
  else
    doc, err = documents.view(path, opts)
    if err == "binary" and opts.focus ~= false and not opts.standalone then return launch(path) end
  end
  if in_external then
    if owner.close and not owner.standalone then owner.close() end
    local ok = external(path, opts)
    if owner.closed then owner.closed() end
    return ok
  end
  if err then
    if opts.standalone then
      if err == "binary" then err = "cannot show a binary file" end
      smelt.quit({ code = 1, message = err })
      return false
    end
    return fail(err)
  end
  local side = opts.placement == "right"
  local old = side and pinned or not side and page
  if old and not old:close() then return false end
  local self = file(doc, opts)
  remember(path)
  self:show(side, opts.line and opts or positions[path] or { line = 1 }, opts.focus == false)
  self:watch()
  return self
end

-- Split a trailing `:line[:column]` off `arg`, unless it names a file.
local function location(arg)
  local path, line, column = arg:match("^(.-):(%d+):(%d+)$")
  if not path then path, line = arg:match("^(.-):(%d+)$") end
  if not path or native.is_file(smelt.path.resolve(arg)) then return arg end
  return path, tonumber(line), tonumber(column)
end

function M.complete_location(query, limit)
  local paths = require("smelt.completers.paths")
  local path = location(query)
  local matches = paths.matches(path, limit, "file")
  if path ~= query then
    local suffix = query:sub(#path + 1)
    for _, item in ipairs(matches.items) do item.insert_text = paths.item_path(item) .. suffix end
  end
  return matches
end

function M.location(arg, mode, standalone)
  local path, line, column = location(arg or "")
  return M.open(path, { mode = mode, line = line, column = column, standalone = standalone })
end

-- Edit Markdown `text` full screen. Each save calls `commit(old, new)`, which
-- returns an error message to refuse it; `closed()` runs once the draft is
-- left. Returns the file, or false when the open one cannot close.
function M.draft(label, text, commit, closed)
  if page and not page:close() then return false end
  local self = file(documents.draft(label, text, commit), { owner = { closed = closed } })
  self:show(false, { line = 1 })
  return self
end

-- Edit the prompt's `text` full screen. Returns whether it opened here.
function M.edit_prompt(text)
  if smelt.settings.editor.default == "external" then return false end
  M.draft("prompt", text, function(old, new)
    if not native.save_prompt(old, new) then return "the prompt changed while editing" end
  end)
  return true
end

-- Open a file link. Returns whether something shows it.
function M.open_link(path, line, column)
  return not not M.open(path, { line = line, column = column })
end

local commands = { edit = "e", e = "e", write = "w", w = "w", quit = "q", close = "q", q = "q", wq = "wq", x = "x" }
function File:ex(ctx)
  local cmd = commands[ctx.command]
  if not cmd or (cmd == "e" and ctx.arg and not ctx.bang) then return false end
  if ctx.arg then fail("unexpected argument for :" .. ctx.command)
  elseif cmd == "q" then self:close(ctx.bang)
  elseif cmd == "e" then
    if ctx.bang then self:reload(true)
    elseif not self.doc.editable then self:edit()
    elseif self:can_close() then self:reload() end
  elseif ctx.bang then fail("cannot force a write")
  elseif cmd == "w" then self:save()
  elseif not self.doc.editable or (cmd == "x" and not self:dirty()) or self:save() then self:close() end
  return true
end

--- The file pinned beside the conversation, if any.
---@return smelt.editor.File?
function M.pinned() return pinned end

-- Pick one of the files opened lately, or any file when there are none.
function M.recent(mode)
  if #recent == 0 or not smelt.frontend.on_session_machine() then return smelt.cmd.run("files") end
  smelt.spawn(function()
    local items = {}
    for _, path in ipairs(recent) do
      local pos = positions[path]
      items[#items + 1] = { path = path, label = smelt.path.display(path),
        description = pinned and pinned.doc.path == path and "pinned" or pos and ("line " .. pos.line) or nil }
    end
    local result = smelt.picker.new({ name = picker, placement = "prompt_docked", items = items }):wait()
    if not result or result.action ~= "enter" then return end
    local pos = positions[result.item.path] or {}
    M.open(result.item.path, {
      mode = mode == "edit" and mode or pos.mode or mode,
      line = pos.line, column = pos.column, label = pos.label, autosave = pos.autosave,
    })
  end)
end

smelt.exit_check("editor", function()
  for _, open in pairs({ page, pinned }) do
    if open:dirty() and not (open.doc.autosave and open:save()) then return "unsaved edits" end
  end
end, { reload = true })

return M
