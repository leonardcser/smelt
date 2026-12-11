-- Built-in /resume command. Centered Telescope-style overlay: results and
-- search input on the left, rendered transcript preview on the right. Keys
-- live in the `resume` keymap scope: by default arrows + Ctrl-J/K navigate,
-- Enter loads, Ctrl-X or Alt-D deletes the highlighted session after a
-- confirmation, and Ctrl-W toggles the
-- workspace filter between "this workspace" (default) and "all sessions".
-- Typing into the input filters.
--
-- Matching is two-tier:
--   * Title + first-user-message: fuzzy match (`smelt.fuzzy`) against cheap
--     meta loaded up front.
--   * Conversation text: case-insensitive substring match against each
--     session's user and assistant text. Loads off the UI thread as soon as the
--     dialog opens and is cached for the dialog lifetime; until it arrives,
--     only title matches show, and content matches merge in when it lands.

local session_tree = require("smelt.session_tree")

local NS_STATE = smelt.ns("smelt.resume.state")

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

local function time_ago(ts_ms, now_ms)
  if ts_ms == nil or ts_ms <= 0 then return "" end
  local delta = math.max(0, (now_ms - ts_ms) / 1000)
  if delta < 60 then return string.format("%ds", math.floor(delta)) end
  if delta < 3600 then return string.format("%dm", math.floor(delta / 60)) end
  if delta < 86400 then return string.format("%dh", math.floor(delta / 3600)) end
  return string.format("%dd", math.floor(delta / 86400))
end

local LEADING, SIZE_COL, TIME_COL, GAP = 1, SIZE_WIDTH, 4, 1
local PREVIEW_MIN_TERM_WIDTH = 100

local function make_render(now_ms)
  return function(entry)
    local prefix = entry.tree_prefix or ""
    local size_str = format_size(entry.size_bytes)
    local ts = (entry.updated_at_ms > 0) and entry.updated_at_ms or entry.created_at_ms
    local meta = string.format(
      "%s%" .. SIZE_COL .. "s%s%-" .. TIME_COL .. "s%s",
      string.rep(" ", LEADING),
      size_str,
      string.rep(" ", GAP),
      time_ago(ts, now_ms),
      string.rep(" ", GAP)
    )
    local marks = { { col = 0, opts = { end_col = #meta, style = { dim = true } } } }
    if prefix ~= "" then
      marks[#marks + 1] = {
        col = #meta,
        opts = { end_col = #meta + #prefix, style = { dim = true } },
      }
    end
    return {
      text  = meta .. prefix .. display_title(entry),
      marks = marks,
    }
  end
end

local function update_state_label(buf, workspace_only)
  buf:clear_ns(NS_STATE)
  local scope = workspace_only and "workspace" or "all"
  local delete = smelt.keymap.label(smelt.keymap.key_for("resume", "delete", "i"))
  local label = " " .. (delete and (delete .. ": delete · ") or "") .. scope .. " "
  buf:mark(NS_STATE, 1, 0, {
    virt_text     = label,
    virt_text_pos = "right_align",
    style         = { dim = true },
  })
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
    if #entries == 0 then
      smelt.notify.error("no saved sessions")
      return
    end

    local current_cwd    = smelt.os.cwd()
    local now_ms         = smelt.time.now_ms()
    local workspace_only = true
    local query          = ""

    -- Title haystacks by session id, built once and ranked in one call per query.
    local title_hays = {}
    for _, e in ipairs(entries) do
      title_hays[e.id] = display_title(e) .. " " .. (e.subtitle or "")
    end

    -- Sessions whose conversation text contains `content_query`, from the
    -- full-text index; matches for an older query are not shown.
    local content_query = nil
    local content_matches = nil

    local function visible_tree()
      local candidates = {}
      for _, e in ipairs(entries) do
        if not workspace_only or e.cwd == current_cwd then
          table.insert(candidates, e)
        end
      end
      if query == "" then return session_tree(candidates, { order = "asc" }) end

      local hays = {}
      for i, e in ipairs(candidates) do hays[i] = title_hays[e.id] end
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
    local overlay

    local input = smelt.input.new({ pad_left = 1, pad_right = 1, placeholder = "filter sessions…" })
    local input_leaf, input_buf = input:win(), input:buf()

    local ui_size = smelt.terminal.size()
    local show_preview = (ui_size.width or 80) >= PREVIEW_MIN_TERM_WIDTH
    local preview_buf, preview_leaf, preview
    if show_preview then
      preview_buf = smelt.buf.new({ readonly = true })
      preview_buf:set_lines({ "" })
      preview_leaf = smelt.win.new(preview_buf, {
        surface = "selectable_text",
        pad_left = 0, pad_right = 0, wrap = false, scrollbar = true,
      })
      preview = require("smelt.session_preview").new(preview_buf, preview_leaf)
    end

    local list = smelt.list.new({
      surface    = "list_inert",
      items      = visible_tree(),
      render     = make_render(now_ms),
      anchor     = "bottom",
      empty_text = "  (no matching sessions)",
    })
    local list_leaf = list:win()

    local function select_bottom()
      local n = list:size()
      if n > 0 then
        list:set_cursor(n)
        list_leaf:set_scroll("tail")
      end
    end

    local function preview_size()
      if not preview_leaf then return 80, 1 end
      local width = preview_leaf:content_width() or 80
      local rect = preview_leaf:rect() or {}
      local height = math.max(1, rect.height or 1)
      return width, height
    end

    local function render_preview()
      if not show_preview then return end
      local e = list:selected()
      if not e then
        preview:clear()
        preview_buf:set_lines({ "  (no session selected)" })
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
      if preview then preview:cancel() end
      if overlay then overlay:close() end
      smelt.task.resume(task_id, value)
    end

    local function submit()
      local e = list:selected()
      if not e then return end
      close(e)
    end

    update_state_label(input_buf, workspace_only)

    input_leaf:on("text_changed", function(raw)
      query = (raw and raw.text) or ""
      if not search_content() then refilter() end
    end)
    list_leaf:on("selection_changed", function() render_preview() end)
    list_leaf:on("resized", function() select_bottom() end)
    if show_preview then
      preview_leaf:on("resized", function() render_preview() end)
    end
    input_leaf:on("submit", function() submit() end)
    list_leaf:on("submit", function() submit() end)
    input_leaf:on("dismiss", function() close(nil) end)
    list_leaf:on("dismiss", function() close(nil) end)
    if show_preview then preview_leaf:on("dismiss", function() close(nil) end) end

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
      title_hays[e.id] = nil
      if content_matches then content_matches[e.id] = nil end
      refilter()
    end

    -- Deleting a session cannot be undone, so it asks first.
    local function delete_selected()
      local e = list:selected()
      if not e then return end
      require("smelt.modal").open({
        title   = "delete session",
        lines   = { "Delete “" .. display_title(e) .. "”?", { { text = "This cannot be undone.", style = { dim = true } } } },
        actions = {
          { label = "Delete", value = "delete" },
          { label = "Cancel", value = "cancel" },
        },
        on_submit = function(value)
          if value == "delete" then delete_session(e) end
        end,
        on_close = function()
          if not resolved then input_leaf:focus() end
        end,
      })
    end

    local function toggle_workspace()
      workspace_only = not workspace_only
      update_state_label(input_buf, workspace_only)
      refilter()
    end

    -- Results and filter share one frame: the filter's top edge is the
    -- separator. With a preview, the split divider is the shared right edge.
    local list_edge = { top = "Comment", left = "Comment" }
    local input_edge = { top = "Comment", left = "Comment", bottom = "Comment" }
    if not show_preview then
      list_edge.right = "Comment"
      input_edge.right = "Comment"
    end
    local list_layout = smelt.ui.frame(smelt.ui.leaf(list_leaf), {
      border = list_edge,
      title = smelt.dialog.title(" sessions "),
    })
    local input_layout = smelt.ui.frame(smelt.ui.leaf(input_leaf), {
      border = input_edge,
    })
    local left = smelt.ui.vbox({
      { list_layout,  height = "fill" },
      { input_layout, height = 3      },
    }, { gap = 0 })
    local root = left
    if show_preview then
      -- Dragging the divider resizes the results and the preview.
      local split = smelt.ui.split("horizontal", { key = "resume", size = "40%", min_first = 30, min_second = 30 })
      root = split:layout(left, smelt.ui.frame(smelt.ui.leaf(preview_leaf), {
        border = { top = "Comment", bottom = "Comment", right = "Comment" },
        title = smelt.dialog.title(" transcript "),
      }))
    end

    overlay = smelt.overlay.new({
      anchor = "center",
      border = "none",
      modal  = true,
      width  = "85%",
      height = "75%",
      layout = root,
      scope  = "resume",
      actions = {
        open             = submit,
        close            = function() close(nil) end,
        toggle_workspace = toggle_workspace,
        delete           = delete_selected,
      },
    })
    list:refresh()
    select_bottom()
    render_preview()
    input_leaf:focus()

    local picked = smelt.task.external(function(id) task_id = id end)
    if picked then smelt.session.load(picked.id) end
  end)
end, { desc = "resume saved session", busy = "reject", startup_ok = true })
