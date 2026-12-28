-- Previews files in a window for tools that step through many of them, such
-- as /files and /search.

local nearby = require("smelt.nearby")
local rows = require("smelt.widgets.rows")

---@class smelt.widgets.FilePreview.Target
---@field path string
---@field line? integer Line to mark and scroll to.
---@field query? string Highlight matches of this text.
---@field regex? boolean Read `query` as a regular expression.

---@class smelt.widgets.FilePreview
local Preview = {}
Preview.__index = Preview

local M = {}

-- Preview files in `win`.
---@param win smelt.win.Win
---@return smelt.widgets.FilePreview
function M.new(win)
  return setmetatable({
    win = win,
    files = nearby.new({
      load = function(target)
        local file, err = smelt.document.file(target.key, { browse = true })
        return file or err
      end,
      warm = function(file, target)
        if type(file) == "string" then return end
        local views = {}
        for _, row in ipairs(target.tops) do
          views[#views + 1] = file:document():warm({ top = row, height = target.height })
        end
        return { release = function() for _, view in ipairs(views) do view:release() end end }
      end,
    }),
  }, Preview)
end

-- The first row to show, keeping some context above `line`.
local function top(win, line)
  if not line then return 1 end
  local height = (win:rect() or {}).height or 0
  return math.max(1, line - math.floor(height / 3))
end

local function show_lines(self, lines)
  self.file, self.placed = nil, nil
  self.win:document(nil)
  self.win:buf():set_lines(lines)
  self.win:set_scroll(1)
end

local function show_file(self, target, file)
  if type(file) == "string" then
    local text = file == "binary" and "binary file" or file == "not a file" and file or ("file unavailable: " .. file)
    return show_lines(self, rows.empty(text))
  end
  file:mark({ query = target.query, regex = target.regex, line = target.line })
  local win = self.win
  -- A file read again keeps the view where the reader put it.
  local again = self.placed == self.key
  if file ~= self.file then
    local scroll, cursor = win:scroll(), win:cursor()
    self.file = file
    win:document(file:document())
    if again and scroll and cursor then
      -- Scroll first: setting the scroll moves the cursor along.
      win:set_scroll(scroll.top)
      win:set_cursor(cursor)
      win:pan(scroll.left)
    end
  end
  if not again then win:set_scroll(top(win, target.line)) end
  self.placed = self.key
end

-- Show `targets[1]`, and keep the files of the others loaded and highlighted,
-- so stepping to a neighbor shows it at once. Hits in one file share its
-- preview.
---@param targets smelt.widgets.FilePreview.Target[]
function Preview:show(targets)
  local target = targets[1]
  if not target then return self:lines({}) end
  local key = table.concat({ target.path, target.line or 0, target.query or "", tostring(target.regex) }, "\0")
  local same = key == self.key
  self.key = key
  -- One load per file, independent warm positions for distant search hits.
  local kept, by_path = {}, {}
  local height = (self.win:rect() or {}).height or smelt.terminal.size().height
  for _, t in ipairs(targets) do
    local entry = by_path[t.path]
    if not entry then
      entry = { key = t.path, tops = {}, height = height }
      by_path[t.path], kept[#kept + 1] = entry, entry
    end
    entry.tops[#entry.tops + 1] = top(self.win, t.line)
    entry.warm_key = table.concat(entry.tops, ":") .. ":" .. height
  end
  if not same then
    local cached = self.files:get(target.path)
    if cached then show_file(self, target, cached) elseif self.placed ~= key then show_lines(self, {}) end
  end
  self.files:keep(kept, function(entry, file)
    if entry.key == target.path then show_file(self, target, file) end
  end)
end

-- Show `lines` instead of a file, as `buf:set_lines` takes them.
function Preview:lines(lines)
  self:forget()
  show_lines(self, lines)
end

-- Drop what is kept, so the next `show` reads the files again: after they
-- may have changed, or on close. The window keeps its rows until then.
function Preview:forget()
  self.key, self.file = nil, nil
  self.files:clear()
end

return M
