-- Built-in /resume command. Telescope-style picker: results above a filter
-- input, and the selected session's transcript (see `smelt.widgets.finder`).
-- Keys live in the `resume` keymap scope: by default arrows + Ctrl-J/K
-- navigate, Enter loads, Ctrl-X or Alt-D deletes the highlighted session
-- after a confirmation, and Ctrl-W switches between this project and all
-- projects. Typing into the input filters.
--
-- This project covers the main checkout and its linked worktrees. A row
-- names where its session ran, right of the title: its worktree, after its
-- project across projects. The title and that name take the color of the
-- row's group, the worktree within one project and the project across all
-- of them, so the names double as the legend. Sessions whose directory or
-- worktree is gone are gray.
--
-- Browse by fork family. While filtering, keep the best name matches
-- nearest the input, then prompts, then the rest of the conversation.

local session_tree = require("smelt.session_tree")
local search = require("smelt.widgets.search")
local spans = require("smelt.widgets.spans")
local kit = require("smelt.widgets.panes")
local glyphs = require("smelt.chrome.glyphs")

local finder = require("smelt.widgets.finder")("resume")

smelt.keymap.scope("resume", {
  desc = "/resume session picker",
  actions = {
    open             = "Resume the selected session",
    close            = "Close the picker",
    toggle_workspace = "Switch between this project and all projects",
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

-- Group colors. The plot series are distinct from each other and follow
-- the theme.
local PALETTE = { "SmeltPlot1", "SmeltPlot2", "SmeltPlot3", "SmeltPlot4", "SmeltPlot5", "SmeltPlot6" }
local MUTED = { fg = "Comment" }

-- Where a session ran shows right of its title in rows at least
-- `PLACE_MIN` wide, in at most `PLACE_SHARE` of the row.
local PLACE_MIN, PLACE_SHARE = 48, 0.35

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

local function project_key(entry)
  return entry.project and entry.project.root or ""
end

local function project_name(entry)
  return entry.project and entry.project.name or "unknown"
end

local function worktree_tag(entry)
  return entry.worktree and (glyphs.worktree .. " " .. entry.worktree)
end

-- Record session `e` as a use of `name` in `times`.
local function note_use(times, name, e)
  local t = times[name] or { first = math.huge, last = 0 }
  t.first = math.min(t.first, e.created_at_ms)
  t.last = math.max(t.last, e.updated_at_ms, e.created_at_ms)
  times[name] = t
end

-- Color the most recent groups in first-use order, so reordering the
-- same groups by activity doesn't shuffle their colors.
local function recent_colors(times)
  local names = {}
  for name in pairs(times) do names[#names + 1] = name end
  table.sort(names, function(a, b)
    if times[a].last ~= times[b].last then return times[a].last > times[b].last end
    return a < b
  end)
  local recent = { table.unpack(names, 1, math.min(#names, #PALETTE)) }
  table.sort(recent, function(a, b)
    if times[a].first ~= times[b].first then return times[a].first < times[b].first end
    return a < b
  end)
  local colors = {}
  for i, name in ipairs(recent) do colors[name] = { fg = PALETTE[i] } end
  return colors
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

    local now_ms = smelt.time.now_ms()
    local query  = ""

    -- This project's name, and whether it has sessions. Without any, the
    -- picker opens on all projects. Gone sessions show gray, so they take
    -- no color.
    local here
    local project_times, worktree_times = {}, {}
    for _, e in ipairs(entries) do
      e.display_title = display_title(e)
      if e.project and e.project.current then
        here = e.project.name
        if e.worktree and not e.gone then note_use(worktree_times, e.worktree, e) end
      end
      if not e.gone then note_use(project_times, project_key(e), e) end
    end
    local all_projects = here == nil
    local project_colors = recent_colors(project_times)
    local worktree_colors = recent_colors(worktree_times)

    local content_matches, match = {}, nil

    local function in_scope(e)
      return all_projects or (e.project and e.project.current)
    end

    local function visible_rows()
      if query == "" then
        local visible = {}
        for _, e in ipairs(entries) do
          if in_scope(e) then visible[#visible + 1] = e end
        end
        return session_tree(visible, { order = "asc" })
      end
      local slug = query:lower()
      local rows = search.ranked(entries, function(e)
        if not in_scope(e) then return end
        if match then
          if e.slug and e.slug:lower() == slug then return match.exact end
          local score = math.max(match.rank(e.display_title, false),
            e.worktree and match.rank(e.worktree, true) or 0,
            all_projects and match.rank(project_name(e), true) or 0)
          if score > 0 then return score end
        end
        local hit = content_matches[e.id]
        if hit then return hit.user_match and 0 or -1 end
      end, "bottom")
      return rows
    end

    -- The color of a row's title and place: its group's, the worktree within
    -- one project and the project across all of them, while the group is
    -- recent; gray once its session's place is gone.
    local function group_color(e)
      if e.gone then return MUTED end
      if all_projects then return project_colors[project_key(e)] end
      return worktree_colors[e.worktree]
    end

    -- Where a session ran, as `{ text, style }` parts: its worktree in its
    -- group's color, or across projects, its project in that color and the
    -- worktree after it in gray.
    local function place_parts(e)
      local style = group_color(e) or MUTED
      local tag = worktree_tag(e)
      if not all_projects then return tag and { { text = tag, style = style } } or {} end
      local parts = { { text = project_name(e), style = style } }
      if tag then parts[2] = { text = " " .. tag, style = MUTED } end
      return parts
    end

    -- The session a first delete press marked; its row turns into the
    -- question, and a second press deletes it.
    local armed_id

    -- One row: the fork rail and title, then where it ran and its age.
    local function render(entry, width)
      width = width or 60
      if armed_id == entry.id then
        local row = spans.cells(width, {
          { text = "delete " .. entry.display_title .. "?", flex = true, style = { fg = "ErrorMsg" } },
        })
        return { text = spans.text(row), spans = row }
      end
      local cells = {}
      if (entry.tree_prefix or "") ~= "" then
        cells[#cells + 1] = { text = entry.tree_prefix, style = MUTED, nogap = true }
      end
      cells[#cells + 1] = { text = entry.display_title, flex = true, nogap = true,
        style = group_color(entry), highlight = match and match.text }
      if width >= PLACE_MIN then
        local room = math.floor(width * PLACE_SHARE)
        for i, part in ipairs(place_parts(entry)) do
          if room < 3 then break end
          local w = math.min(smelt.text.width(part.text), room)
          cells[#cells + 1] = { text = part.text, w = w, style = part.style, nogap = i > 1, highlight = match and match.name }
          room = room - w
        end
      end
      local ts = entry.updated_at_ms > 0 and entry.updated_at_ms or entry.created_at_ms
      cells[#cells + 1] = { text = kit.ago(ts, now_ms), w = 4, align = "right", style = MUTED }
      return { spans = spans.cells(width, cells) }
    end

    local task_id
    local resolved = false
    local overlay, surface

    local input = smelt.input.new({ placeholder = "filter sessions" })
    local input_leaf = input:win()

    local preview_buf = smelt.buf.new({ readonly = true })
    local preview_leaf = smelt.ui.text({ buf = preview_buf, wrap = false })
    local preview = require("smelt.session_preview").new(preview_buf, preview_leaf)

    local list = smelt.list.new({
      surface     = "list_inert",
      render      = render,
      anchor      = "bottom",
      hide_cursor = true,
    })
    local list_leaf = list:win()

    -- What the empty list says: no sessions at all, none here, or no match.
    local function empty_text()
      if #entries == 0 then return "no saved sessions" end
      if query ~= "" then return "no matching sessions" end
      return "no sessions in this project"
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
      if not e then return preview:clear() end
      local width, height = preview_size()
      local hit = content_matches[e.id]
      preview:render(e.id, { width = width, height = height, updated_at_ms = e.updated_at_ms,
        query = query, history_idx = hit and hit.history_idx })
    end

    local function refilter(keep)
      list:set_empty_text(empty_text())
      list:set_items(visible_rows(), keep and { key = function(row) return row.id end })
      local e = list:selected()
      if not keep or not e or e.id ~= keep.id then select_bottom() end
      render_preview()
    end

    local content_search
    local function filter(q)
      if content_search then content_search:remove() end
      content_search = nil
      query, content_matches, match = q, {}, search.names(q)
      if utf8.len(q) < 3 then return refilter() end

      -- Show metadata and content matches together. Only preserve navigation
      -- that happened while this particular search was in flight.
      local initial = list:selected()
      content_search = smelt.spawn(function()
        local matches = __smelt_internal.session.search_matches(q)
        if resolved or q ~= query then return end
        content_matches = matches or {}
        local current = list:selected()
        if current == initial then current = nil end
        refilter(current)
      end)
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

    input_leaf:on("text_changed", function(raw) filter(raw and raw.text or "") end)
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
      content_matches[e.id] = nil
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
      all_projects = not all_projects
      refilter(list:selected())
    end

    local function narrow()
      return (list_leaf:content_width() or PLACE_MIN) < PLACE_MIN
    end

    surface = require("smelt.surface").new("resume", false, {
      title = function() return all_projects and narrow() and "all sessions" or "sessions" end,
      context = function()
        if #entries == 0 then return nil end
        local e = narrow() and list:selected()
        if e then
          if not all_projects and not e.worktree then return project_name(e) end
          if not match then return place_parts(e) end
          local parts = {}
          for _, part in ipairs(place_parts(e)) do
            for _, run in ipairs(spans.matched(part.text, part.style, match.name)) do parts[#parts + 1] = run end
          end
          return parts
        end
        return all_projects and "all projects" or (here or "this project")
      end,
      hints = function()
        local actions = {}
        if armed_id then return { { action = "delete", mode = "i" }, { "esc", "keep" } } end
        if list:selected() then actions[#actions + 1] = { action = "open", label = "resume", mode = "i" } end
        if #entries > 0 then
          actions[#actions + 1] = {
            action = "toggle_workspace", label = all_projects and "this project" or "all projects", mode = "i",
          }
        end
        if list:selected() then actions[#actions + 1] = { action = "delete", mode = "i" } end
        actions[#actions + 1] = kit.KEYS
        return actions
      end,
    })
    overlay = finder({
      list = list_leaf, input = input_leaf, preview = preview_leaf, on_select = on_select,
      key = "resume", size = "55%", min_size = 60, min_preview = 50,
      surface = surface, on_resize = render_preview,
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
