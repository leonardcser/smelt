-- /files and /search: find workspace or Git-tracked files by name, or search
-- their contents, with a source preview beside the results.
local nearby = require("smelt.nearby")
local provider_rows = require("smelt.widgets.provider_rows")

local active = false
local FILE_LIMIT = 500
-- Results on each side of the selection whose files stay loaded.
local NEAR = 2

smelt.keymap.scope("file_finder", {
  desc = "/files and /search pickers",
  actions = {
    open  = "Open the selected result",
    close = "Close the picker",
  },
  keys = {
    { "", "<CR>",  "open"  },
    { "", "<Esc>", "close" },
    { "", "<C-c>", "close" },
  },
})

-- Shows one file in the preview pane. `show(targets)` shows `targets[1]`,
-- `{ path, line?, query?, regex? }`, and keeps the files of the others
-- loaded and highlighted, so stepping to a neighbor shows it at once. Hits
-- in one file share its preview. Returns the show function and one that
-- drops what is kept, for after an editor changed files or on close.
local function previewer(preview, preview_buf)
  -- The first preview row, keeping some context above the focused line.
  local function top(line)
    if not line then return 1 end
    local height = (preview:rect() or {}).height or 0
    return math.max(1, line - math.floor(height / 3))
  end
  local files = nearby.new({
    load = function(target) return (smelt.document.file(target.path)) end,
    warm = function(file, target)
      local height = (preview:rect() or {}).height or smelt.terminal.size().height
      return file:document():warm({ top = top(target.line), height = height })
    end,
  })
  local key, shown
  local function notice(text)
    shown = nil
    preview:document(nil)
    preview_buf:set_lines({ "  " .. text })
  end
  local function show(targets)
    local target = targets[1]
    local next_key = target
      and table.concat({ target.path, target.line or 0, target.query or "", tostring(target.regex) }, "\0") or false
    if next_key == key then return end
    key = next_key
    if not target then
      files:clear()
      return notice("(no file selected)")
    end
    local file, err = files:get(target.path)
    if not file then file, err = smelt.document.file(target.path) end
    -- The selection's file, when it opened, and its neighbors' files.
    local kept = {}
    for i, t in ipairs(targets) do
      if i > 1 or file then
        kept[#kept + 1] = { key = t.path, path = t.path, line = t.line, value = i == 1 and file or nil }
      end
    end
    files:keep(kept)
    if not file then
      return notice(err == "binary" and "(binary file)" or err == "not a file" and "(not a file)"
        or ("(file unavailable: " .. (err or "cannot read file") .. ")"))
    end
    file:mark({ query = target.query, regex = target.regex, line = target.line })
    if file ~= shown then
      shown = file
      preview:document(file:document())
    end
    preview:set_scroll(top(target.line))
  end
  return show, function()
    key, shown = nil, nil
    files:clear()
  end
end

-- `first`, the target of result `index`, then the targets `target_at`
-- gives for the results up to `NEAR` away, nearest first.
local function around(first, index, target_at)
  local targets = { first }
  for distance = 1, NEAR do
    targets[#targets + 1] = target_at(index + distance)
    if index > distance then targets[#targets + 1] = target_at(index - distance) end
  end
  return targets
end

-- The overlay both pickers share: results above a query input, and a preview
-- pane on terminals wide enough for one. `spec` supplies the behaviour:
-- `query(text)`, `move(delta)`, `selected()`, `submit()`, `close()` and an
-- optional `layout()` run before the list paints at a new height, plus the
-- results window `list_win`, the `list_width` beside the preview, the
-- `surface` it shows on and the initial query `text`.
local function shell(spec)
  local ui = { closed = false }

  local input = smelt.input.new({
    text = spec.text, placeholder = spec.placeholder, pad_left = 1, pad_right = 1,
  }):win()
  local count_buf = smelt.buf.new({ readonly = true })
  count_buf:set_lines({ "" })
  local count_win = smelt.win.new(count_buf, {
    surface = "inert", wrap = false, scrollbar = false,
    pad_right = 1, style = "Comment", focus_on_click = input,
  })
  local count_size = smelt.ui.sizer(6, 1)
  function ui.count(label)
    if count_buf:line(1) == label then return end
    count_buf:set_lines({ label })
    count_size:set_size(#label + 1, 1)
  end

  ui.list_win = spec.list_win
  local preview_buf = smelt.buf.new({ readonly = true })
  local preview = smelt.win.new(preview_buf, {
    name = spec.name .. ".preview", surface = "selectable_text", wrap = false, scrollbar = true, gutter = "line_numbers",
  })
  local show, forget = previewer(preview, preview_buf)
  -- The preview needs room beside the list; narrower terminals show the list alone.
  local function wants_preview() return (smelt.terminal.size().width or 80) >= 100 end
  local show_preview = wants_preview()
  local shown = {}
  -- Show `targets[1]` and keep the others ready (see `previewer`).
  function ui.preview(targets)
    shown = targets
    if show_preview then show(targets) end
  end

  -- Open `path` in the editor. A standalone picker stays open for the next
  -- file and shows what the editor saved; an overlay hands back to the
  -- session.
  function ui.edit(path, line)
    if not spec.surface.standalone then ui.close() end
    local ok, err = smelt.terminal.open_editor(path, { line = line })
    if not ok then smelt.notify.error(err or "could not open editor") end
    if ui.closed then return end
    forget()
    ui.preview(shown)
  end

  local overlay
  function ui.close()
    if ui.closed then return end
    ui.closed, active = true, false
    forget()
    spec.close()
    if overlay then overlay:close() end
  end

  -- End the picker because it cannot run, saying why.
  function ui.fail(reason)
    spec.surface:fail(reason)
    ui.close()
  end

  input:scope("list.nav", smelt.list.nav(spec.move))
  local actions = { open = function() spec.submit() end, close = function() ui.close() end }
  input:on("text_changed", function(event) spec.query((event and event.text) or "") end)
  input:on("submit", spec.submit)
  ui.list_win:on("submit", spec.submit)
  ui.list_win:on("selection_changed", spec.selected)
  for _, win in ipairs({ input, ui.list_win, preview }) do win:on("dismiss", ui.close) end

  -- Dragging the divider resizes the results and the preview; the handle
  -- outlives remounts so the chosen width survives terminal resizes.
  local split = smelt.ui.split("horizontal", { key = "file_finder", size = spec.list_width or "40%", min_first = 30, min_second = 30 })
  local function mount()
    -- Results and input share one frame: the input's top edge is the
    -- separator. With a preview, the split divider is the shared right edge.
    -- Filling the terminal, the picker keeps only those inner lines.
    local framed = not spec.surface.standalone
    local edge = framed and "Comment" or nil
    local list_edge = { top = edge, left = edge }
    local input_edge = { top = "Comment", left = edge, bottom = edge }
    if not show_preview then
      list_edge.right = edge
      input_edge.right = edge
    end
    local left = smelt.ui.vbox({
      { smelt.ui.frame(smelt.ui.leaf(ui.list_win), { border = list_edge }), height = "fill" },
      { smelt.ui.frame(smelt.ui.hbox({
        { smelt.ui.leaf(input), width = "fill" },
        { smelt.ui.leaf(count_win, { size = count_size }), width = "fit" },
      }, { gap = 0 }), { border = input_edge }), height = framed and 3 or 2 },
    }, { gap = 0 })
    local root = left
    if show_preview then
      root = split:layout(left, smelt.ui.frame(smelt.ui.leaf(preview), framed and {
        border = { top = "Comment", bottom = "Comment", right = "Comment" },
        title = smelt.dialog.title(" preview "),
      } or {}))
    end
    overlay = spec.surface:overlay({
      name = spec.name, anchor = "center", border = "none", layout = root,
      scope = "file_finder", actions = actions,
    })
  end
  mount()
  input:focus()
  if spec.layout then
    ui.list_win:set_renderer(function() if not ui.closed then spec.layout() end end)
  end
  ui.list_win:on("resized", function()
    local wide = wants_preview()
    if ui.closed or wide == show_preview then return end
    show_preview = wide
    mount()
    input:focus()
    if wide then show(shown) end
  end)
  return ui
end

-- `opts.tracked` lists Git-tracked files only, `opts.query` starts the
-- search and `opts.surface` is where the picker shows.
local function open_files(opts)
  local tracked = opts.tracked
  local cwd = smelt.os.cwd()
  local result_root = cwd
  local source = tracked and "git" or "workspace"
  local query, displayed_query = opts.query or ""
  local ui, list, poll

  local function target_at(index)
    local item = list:visible()[index]
    return item and { path = smelt.path.join(result_root, item.path) }
  end

  local function show_selected()
    local index = list:cursor()
    local target = index and target_at(index)
    ui.preview(target and around(target, index, target_at) or {})
  end

  local function submit()
    local item = list:selected()
    if not item then return end
    if not tracked then smelt.files.accept(item, { cwd = result_root }) end
    ui.edit(smelt.path.join(result_root, item.path))
  end

  local function show(ranked, reset)
    local items = {}
    for i = #ranked, 1, -1 do items[#items + 1] = ranked[i] end
    local visible = list:visible()
    local same = #items == #visible
    if same then
      for i, item in ipairs(items) do
        if visible[i].path ~= item.path then same = false; break end
      end
    end
    if same and not reset then return end
    if reset or list:selected() == nil then
      list:set_items(items)
      list:set_cursor(#items)
      ui.list_win:set_scroll("tail")
    else
      list:set_items(items, { key = function(item) return item.path end })
    end
    show_selected()
  end

  local function refilter(reset)
    local result = smelt.files.search(query, { cwd = cwd, source = source, limit = FILE_LIMIT, include_dirs = false })
    if result.status == "error" then
      ui.fail(result.message or "cannot search files")
      return
    end
    if provider_rows.should_keep_stale_rows(result, result.items, list:visible()) then return end
    result_root = result.root or cwd
    ui.count(string.format("%d / %d", result.total_matched, result.total_files))
    show(result.items, reset or displayed_query ~= query)
    displayed_query = query
  end

  list = smelt.list.new({
    surface = "list_inert",
    items = {},
    render = require("smelt.widgets.file_row").render,
    anchor = "bottom",
    empty_text = "  (no matching files)",
  })
  ui = shell({
    name = "smelt.files",
    placeholder = tracked and "find tracked files…" or "find files…",
    surface = opts.surface,
    list_win = list:win(),
    text = query,
    query = function(text) query = text; refilter(true) end,
    move = function(delta) list:move_cursor(delta); show_selected() end,
    selected = show_selected,
    submit = submit,
    close = function() if poll then poll:remove() end end,
  })
  poll = smelt.timer.every(100, function() if not ui.closed then refilter(false) end end)
  refilter(true)
end

-- Takes the options of `open_files`, and `opts.regex` to read the query as
-- a regular expression.
local function open_search(opts)
  local cwd = smelt.os.cwd()
  local source = opts.tracked and "git" or "workspace"
  local query = opts.query or ""
  -- The search being typed, and the one whose rows the list shows. They
  -- differ until the new search finds a row or finishes, so typing never
  -- flashes an empty list. Rows are reversed: match 1 sits above the input.
  local search, shown, version
  -- 1-based index of the selected match in `shown`, and its match count.
  local selected, rows = 1, 0
  local ui, poll
  local list_buf = smelt.buf.new()
  local list_win = smelt.win.new(list_buf, {
    surface = "list_inert", kind = "list",
    pad_left = 1, pad_right = 1, scrollbar = false,
  })

  local function height() return (ui.list_win:rect() or {}).height or 0 end

  local function selected_item()
    if not shown then return nil end
    return shown:item(ui.list_win:cursor() or 1)
  end

  local function target(item)
    return { path = smelt.path.join(shown:root(), item.path), line = item.line, query = query, regex = opts.regex }
  end

  local function target_at(index)
    local row = shown:row(index)
    local item = row and shown:item(row)
    return item and target(item)
  end

  local function show_selected()
    local item = selected_item()
    if item then selected = item.index end
    ui.preview(item and around(target(item), item.index, target_at) or {})
  end

  -- The message the list shows instead of matches, if any.
  local notice_text

  local function draw_notice()
    local text = notice_text
    local lines = {}
    for i = 1, math.max(0, height() - 1) do lines[i] = "" end
    lines[#lines + 1] = text
    list_buf:set_lines(lines)
    list_buf:mark(smelt.ns("smelt.search"), #lines, 0, { end_col = #text, style = { dim = true } })
    ui.list_win:set_scroll("tail")
    ui.list_win:set_cursor(#lines)
  end

  local function notice(text)
    if shown then shown:cancel() end
    shown, notice_text = nil, text
    ui.list_win:document(nil)
    draw_notice()
    show_selected()
  end

  local function start()
    if search and search ~= shown then search:cancel() end
    search, version = nil, nil
    if query == "" then
      ui.count("")
      return notice("  (type to search)")
    end
    local err
    search, err = smelt.files.grep(query, {
      cwd = cwd, source = source, regex = opts.regex, reverse = true,
      icons = smelt.settings.file_icons
        and { colors = smelt.settings.file_icon_colors, light = smelt.theme.current().light } or nil,
    })
    if not search then
      ui.count("")
      return notice("  " .. (err or "cannot search"))
    end
    search:fill(height())
  end

  -- Rows of a reversed document grow above; keep the selection and the rows
  -- on screen still.
  local function shift(added)
    if added ~= 0 then ui.list_win:set_scroll(math.max(1, ui.list_win:scroll().top + added)) end
    ui.list_win:set_cursor(shown:row(selected) or 1)
  end

  local function update()
    if not search then return end
    local progress = search:progress()
    if progress.version == version then return end
    version = progress.version
    local label = string.format("%d %s", progress.total, progress.total == 1 and "match" or "matches")
    if not progress.done and progress.files_total > 0 then
      label = string.format("%s · %d%%", label, math.floor(100 * progress.files_searched / progress.files_total))
    end
    ui.count(label)
    if shown == search then
      rows = progress.rows
      shift(search:sync())
    elseif progress.rows > 0 then
      if shown then shown:cancel() end
      search:sync()
      shown, selected, rows, notice_text = search, 1, progress.rows, nil
      ui.list_win:document(search:document())
      ui.list_win:set_scroll("tail")
      local row = search:row(1)
      if row then ui.list_win:set_cursor(row) end
      show_selected()
    elseif progress.done then
      notice("  (no matches)")
    end
    -- A search started while the file index was still building covers only
    -- part of the workspace; run it again once that one is done.
    if progress.done and progress.indexing then start() end
  end

  local function move(delta)
    if not shown then return end
    local index = math.max(1, math.min(rows, selected - delta))
    local row = shown:row(index)
    if row then ui.list_win:set_cursor(row) end
    show_selected()
  end

  local function submit()
    local item = selected_item()
    if not item then return end
    ui.edit(smelt.path.join(shown:root(), item.path), item.line)
  end

  ui = shell({
    name = "smelt.search",
    placeholder = (opts.regex and "regex search " or "search ") .. (opts.tracked and "tracked files…" or "files…"),
    surface = opts.surface,
    list_win = list_win,
    text = query,
    list_width = "55%",
    query = function(text) query = text; start(); update() end,
    move = move,
    selected = show_selected,
    submit = submit,
    layout = function()
      if search and search ~= shown then search:fill(height()) end
      if shown then
        shift(shown:fill(height()))
      elseif notice_text then
        draw_notice()
      end
    end,
    close = function()
      if poll then poll:remove() end
      if search then search:cancel() end
      if shown then shown:cancel() end
    end,
  })
  poll = smelt.timer.every(16, function() if not ui.closed then update() end end)
  start()
end

-- The options of a picker from its query and flag values.
local function options(query, flags)
  return { tracked = flags.git, regex = flags.regex, query = query }
end

local function opener(open)
  return function(opts, standalone)
    if active then return end
    active = true
    opts.surface = require("smelt.surface").new({ standalone = standalone, width = 0.85, height = 0.75 })
    open(opts)
  end
end
local files, search = opener(open_files), opener(open_search)

smelt.cmd.register("files", function(_, args, flags) files(options(args[1], flags)) end,
  { desc = "find workspace or Git-tracked files", spec = require("smelt.subcommands.files"), busy = "run" })
smelt.cmd.register("search", function(_, args, flags) search(options(args[1], flags)) end,
  { desc = "search workspace or Git-tracked file contents", spec = require("smelt.subcommands.search"), busy = "run" })
smelt.cli.on_command("files", function(args, flags) files(options(args[1], flags), true) end)
smelt.cli.on_command("search", function(args, flags) search(options(args[1], flags), true) end)
