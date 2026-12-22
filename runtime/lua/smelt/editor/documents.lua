-- What a file view shows. A document owns its buffer and its revision, and
-- every kind answers the same calls, so the view never asks which it has:
--
--   label, lang   its shown name and its language
--   path?         the file behind it; a draft has none
--   buf           the buffer to open a window on
--   editable      whether the window edits the text
--   autosave?     save edits after a pause and on close, without asking
--   attach(win)   connect a new window on `buf`
--   lines(first, last), column(win)   its source text and source column
--   dirty(), current()   unsaved edits; whether the file is as last read
--   save(), reload(win)  return an error message, or nil once done

local native = __smelt_internal.editor
local M = {}

local UNDO = 1000

local Text = { editable = true }
Text.__index = Text

function Text:attach(win) native.syntax(win, self.path or (self.label .. "." .. self.lang)) end

function Text:lines(first, last)
  local lines = {}
  for i = first, last do lines[#lines + 1] = self.buf:line(i) end
  return lines
end

function Text:column(win) return native.column(win) or 1 end
function Text:dirty() return self.store:dirty(self.buf) end
function Text:current() return self.store:current() end
function Text:save() return self.store:save(self.buf) end

function Text:reload()
  local store, err = self.load()
  if not store then return err end
  store:install(self.buf)
  self.store = store
end

local function text(doc)
  local store, err = doc.load(true)
  if not store then return nil, err end
  doc.store, doc.buf = store, smelt.buf.new({ undo = UNDO })
  store:install(doc.buf)
  return setmetatable(doc, Text)
end

-- The editable file at `path`, which its first save creates when missing.
function M.file(path, opts)
  return text({
    path = path, label = opts.label or smelt.path.display(path), lang = smelt.path.extension(path),
    autosave = opts.autosave,
    load = function(create) return native.load(path, create or false) end,
  })
end

-- Markdown text whose saves go to `commit(old, new)`, which returns an error
-- message to refuse one.
function M.draft(label, saved, commit)
  local store = {}
  function store:install(buf) buf:set_source(saved) end
  function store:dirty(buf) return buf:source() ~= saved end
  function store:current() return true end
  function store:save(buf)
    local source = buf:source()
    local err = commit(saved, source)
    if err then return err end
    saved = source
  end
  return text({ label = label, lang = "md", load = function() return store end })
end

local View = { editable = false }
View.__index = View

function View:attach(win) win:document(self.preview:document()) end
function View:lines(first, last) return self.preview:lines(first, last) end
function View:column(win)
  local row = win:cursor() or 1
  return native.column(win, self:lines(row, row)[1]) or 1
end
function View:dirty() return false end
function View:current() return false end
function View:save() return "read only" end

function View:reload(win)
  local preview, err = smelt.document.file(self.path)
  if not preview then return err end
  self.preview = preview
  self:attach(win)
end

-- A read-only view of the file at `path`. The error is `"binary"` for a file
-- without text.
function M.view(path, opts)
  local preview, err = smelt.document.file(path)
  if not preview then return nil, err end
  return setmetatable({
    path = path, label = opts.label or smelt.path.display(path), lang = smelt.path.extension(path),
    preview = preview, buf = smelt.buf.new(),
  }, View)
end

return M
