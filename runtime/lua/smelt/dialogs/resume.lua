-- Built-in /resume command. Telescope-style picker: results above a filter
-- input, and the selected session's transcript (see `smelt.widgets.finder`).
-- Keys live in the `resume` keymap scope: by default arrows + Ctrl-J/K
-- navigate, Enter loads, Ctrl-X or Alt-D deletes the highlighted session
-- after a confirmation, and Ctrl-W toggles the workspace filter between
-- this workspace (default) and all workspaces. Typing into the input
-- filters.
--
-- Matching is two-tier:
--   * Title + first-user-message: fuzzy match (`smelt.fuzzy`) against cheap
--     meta loaded up front.
--   * Conversation text: case-insensitive substring search in the full-text
--     index off the UI thread. Merge matches for the current query only.

local session_tree = require("smelt.session_tree")
local spans = require("smelt.widgets.spans")
local kit = require("smelt.widgets.panes")

local finder = require("smelt.widgets.finder")("resume")

smelt.keymap.scope("resume", {
  desc = "/resume session picker",
  actions = {
    open             = "Resume the selected session",
    close            = "Close the picker",
    toggle_workspace = "Switch between this workspace and all sessions",
    delete           = "Delete the selected session",
  },
  keys = {
    { "", "<CR>",  "open"             },
    { "", "<Esc>", "close"            },
    { "", "<C-c>", "close"            },
    { "", "<C-w>", "toggle_workspace" },
    { "", "<C-x>", "delete"           },
    { "", "<M-d>", "delete"           },
  },
})

local function is_junk(s)
  if s == nil then return true end
  local t = s:match("^%s*(.-)%s*$") or ""
  if t == "" then return true end
  if t:lower() == "untitled" then return true end
  local first = t:sub(1, 1)
  if first == "/" or first == "\0" then return true end
  return false
end

local function display_title(entry)
  local raw
  if not is_junk(entry.title) then
    raw = entry.title
  elseif not is_junk(entry.subtitle) then
    raw = entry.subtitle
  end
  local title = "Untitled"
  if raw ~= nil then
    local line = raw:match("([^\n]*)") or raw
    title = line:match("^%s*(.-)%s*$") or line
  end
  return title
end

local SIZE_WIDTH = 6

local function format_size(bytes)
  if bytes == nil or bytes <= 0 then return "" end
  if bytes < 1024 then return string.format("%dB", bytes) end

  local units = { "K", "M", "G", "T", "P" }
  local value = bytes / 1024
  local unit_idx = 1
  local text = string.format("%.1f%s", value, units[unit_idx])
  while #text > SIZE_WIDTH and unit_idx < #units do
    value = value / 1024
    unit_idx = unit_idx + 1
    text = string.format("%.1f%s", value, units[unit_idx])
  end
  if #text > SIZE_WIDTH then
    text = string.format("%.0f%s", value, units[unit_idx])
  end
  return text
end

-- One row: the fork rail, the title, then its size and age on the right.
-- `armed()` names the session a first delete press marked; its row turns
-- into the question.
local function make_render(now_ms, armed)
  return function(entry, width)
    local ts = (entry.updated_at_ms > 0) and entry.updated_at_ms or entry.created_at_ms
    if armed() == entry.id then
      local row = spans.cells(width or 60, {
        { text = "delete " .. entry.display_title .. "?", flex = true, style = { fg = "ErrorMsg" } },
      })
      return { text = spans.text(row), spans = row }
    end
    local cells = {
      { text = entry.tree_prefix or "", style = { fg = "Comment" }, nogap = true },
      { text = entry.display_title, flex = true, nogap = true },
      { text = format_size(entry.size_bytes), w = SIZE_WIDTH, align = "right", min = 44, style = { fg = "Comment" } },
      { text = kit.ago(ts, now_ms), w = 4, align = "right", style = { fg = "Comment" } },
    }
    if cells[1].text == "" then table.remove(cells, 1) end
    local row = spans.cells(width or 60, cells)
    return { text = spans.text(row), spans = row }
  end
end

-- Wire the `--resume` CLI flag (declared in `smelt/early/resume.lua`) to a
-- startup action: nil = no flag, "" = open picker, else = load that session.
smelt.events.on("ready", function(ctx)
  if ctx.kind ~= "launch" then return end
  local v = smelt.cli.get("resume")
  if v == nil then return end
  if v == "" then
    smelt.cmd.run("resume")
  else
    __smelt_internal.session.__load_now(v)
  end
end)

-- True while the session list loads, so repeated triggers open one picker.
local loading = false

smelt.cmd.register("resume", function()
  if loading then return end
  loading = true
  smelt.spawn(function()
    local entries, err = smelt.session.list()
    loading = false
    if not entries then
      smelt.notify.error(err)
      return
    end

    local current_cwd    = smelt.os.cwd()
    local now_ms         = smelt.time.now_ms()
    local workspace_only = true
    local query          = ""

    -- Sessions whose conversation text contains `content_query`, from the
    -- full-text index; matches for an older query are not shown.
    local content_query = nil
    local content_matches = nil

    local function visible_tree()
      local candidates = {}
      for _, e in ipairs(entries) do
        if not workspace_only or e.cwd == current_cwd then
          e.display_title = e.display_title or display_title(e)
          table.insert(candidates, e)
        end
      end
      if query == "" then return session_tree(candidates, { order = "asc" }) end

      local hays = {}
      for i, e in ipairs(candidates) do
        e.search_text = e.search_text or (e.display_title .. " " .. (e.subtitle or ""))
        hays[i] = e.search_text
      end
      local matched = {}
      for _, i in ipairs(smelt.fuzzy.rank(hays, query)) do matched[i] = true end
      local content = content_query == query and content_matches or {}
      local visible = {}
      for i, e in ipairs(candidates) do
        if matched[i] or content[e.id] then
          table.insert(visible, e)
        end
      end
      return session_tree(visible, { order = "asc" })
    end

    local task_id
    local resolved = false
    local overlay, surface

    local input = smelt.input.new({ placeholder = "filter sessions" })
    local input_leaf = input:win()

    local preview_buf = smelt.buf.new({ readonly = true })
    local preview_leaf = smelt.ui.text({ buf = preview_buf, wrap = false, pad_left = 1, pad_right = 1 })
    local preview = require("smelt.session_preview").new(preview_buf, preview_leaf)

    -- The session a first delete press marked; a second press deletes it.
    local armed_id
    local list = smelt.list.new({
      surface     = "list_inert",
      render      = make_render(now_ms, function() return armed_id end),
      anchor      = "bottom",
      hide_cursor = true,
    })
    local list_leaf = list:win()

    -- What the empty list says: no sessions at all, none here, or no match.
    local function empty_text()
      if #entries == 0 then return "no saved sessions" end
      if query ~= "" then return "no matching sessions" end
      return "no sessions in this workspace"
    end

    local function select_bottom()
      local n = list:size()
      if n > 0 then
        list:set_cursor(n)
        list_leaf:set_scroll("tail")
      end
    end

    local function preview_size()
      local width = preview_leaf:content_width() or 80
      local rect = preview_leaf:rect() or {}
      local height = math.max(1, rect.height or 1)
      return width, height
    end

    local on_select, selected = smelt.ui.selection()
    local function disarm()
      if not armed_id then return end
      armed_id = nil
      list:redraw()
    end

    local function render_preview()
      local e = list:selected()
      if armed_id and (not e or e.id ~= armed_id) then disarm() end
      selected(e)
      -- The hints follow the selection.
      if surface then surface:invalidate() end
      if not preview_leaf:rect() then preview:cancel(); return end
      if not e then
        preview:clear()
        preview_buf:set_lines({})
        preview_leaf:set_scroll(1)
        return
      end
      local width, height = preview_size()
      preview:render(e.id, { width = width, height = height, updated_at_ms = e.updated_at_ms })
    end

    -- Session the last refilter selected. Late content matches keep a row the
    -- user moved to instead of jumping back to the newest match.
    local auto_selected_id = nil

    local function refilter()
      list:set_empty_text(empty_text())
      list:set_items(visible_tree())
      select_bottom()
      local e = list:selected()
      auto_selected_id = e and e.id
      render_preview()
    end

    local function merge_content(q, ids)
      if resolved or q ~= query then return end
      local set = {}
      for _, id in ipairs(ids) do set[id] = true end
      content_query, content_matches = q, set
      local e = list:selected()
      if e and e.id ~= auto_selected_id then
        list:set_empty_text(empty_text())
        list:set_items(visible_tree(), { key = function(e) return e.id end })
        render_preview()
      else
        refilter()
      end
    end

    local content_search

    -- Starts the content search for the current query and returns whether it
    -- did. Its result refilters, so the list changes once per query instead
    -- of flashing title-only matches first.
    local function search_content()
      if content_search then content_search:remove() end
      content_search = nil
      local q = query
      if q == "" then return false end
      content_search = smelt.spawn(function()
        merge_content(q, smelt.session.search(q) or {})
      end)
      return true
    end

    local function close(value)
      if resolved then return end
      resolved = true
      if content_search then content_search:remove() end
      preview:cancel()
      if overlay then overlay:close() end
      preview_leaf:close()
      smelt.task.resume(task_id, value)
    end

    local function submit()
      local e = list:selected()
      if not e then return end
      close(e)
    end

    input_leaf:on("text_changed", function(raw)
      query = (raw and raw.text) or ""
      if not search_content() then refilter() end
    end)
    list_leaf:on("selection_changed", function() render_preview() end)
    preview_leaf:on("resized", render_preview)
    input_leaf:on("submit", function() submit() end)
    list_leaf:on("submit", function() submit() end)
    -- Esc first takes back a marked delete, then closes.
    local function dismiss()
      if armed_id then
        disarm()
        if surface then surface:invalidate() end
        return
      end
      close(nil)
    end
    input_leaf:on("dismiss", dismiss)
    list_leaf:on("dismiss", dismiss)
    preview_leaf:on("dismiss", dismiss)

    -- Moving the cursor fires `selection_changed`, which renders the preview.
    input_leaf:scope("list.nav", smelt.list.nav(function(delta) list:move_cursor(delta) end))

    local function delete_session(e)
      if resolved then return end
      local deleted, err = smelt.session.delete(e.id)
      if not deleted then
        smelt.notify.error(err)
        return
      end
      for i, x in ipairs(entries) do
        if x.id == e.id then table.remove(entries, i); break end
      end
      if content_matches then content_matches[e.id] = nil end
      refilter()
    end

    -- Deleting a session cannot be undone, so the first press marks the
    -- row and a second press deletes.
    local function delete_selected()
      local e = list:selected()
      if not e then return end
      if armed_id == e.id then
        armed_id = nil
        delete_session(e)
        return
      end
      armed_id = e.id
      list:redraw()
      if surface then surface:invalidate() end
    end

    local function toggle_workspace()
      workspace_only = not workspace_only
      refilter()
    end

    surface = require("smelt.surface").new("resume", false, {
      title = "sessions",
      context = function()
        if #entries == 0 then return nil end
        return workspace_only and "this workspace" or "all workspaces"
      end,
      hints = function()
        local actions = {}
        if armed_id then return { { action = "delete", mode = "i" }, { "esc", "keep" } } end
        if list:selected() then actions[#actions + 1] = { action = "open", label = "resume", mode = "i" } end
        if #entries > 0 then
          actions[#actions + 1] = { action = "toggle_workspace", label = workspace_only and "all" or "workspace", mode = "i" }
        end
        if list:selected() then actions[#actions + 1] = { action = "delete", mode = "i" } end
        actions[#actions + 1] = kit.KEYS
        return actions
      end,
    })
    overlay = finder({
      list = list_leaf, input = input_leaf, preview = preview_leaf, on_select = on_select,
      key = "resume", surface = surface, on_resize = render_preview,
      actions = {
        open = submit, close = dismiss,
        toggle_workspace = toggle_workspace, delete = delete_selected,
      },
    })
    -- Populate once the overlay has resolved the list width.
    refilter()

    local picked = smelt.task.external(function(id) task_id = id end)
    if picked then smelt.session.load(picked.id) end
  end)
end, { desc = "resume saved session", busy = "reject", startup_ok = true })
