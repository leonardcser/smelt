-- /files and /search: find workspace or Git-tracked files by name, or search
-- their contents, with a source preview beside the results.
local finder = require("smelt.widgets.finder")
local frame = require("smelt.chrome.frame")
local files = require("smelt.widgets.file_row")
local search = require("smelt.widgets.search")
local finders = { ["smelt.files"] = finder("files"), ["smelt.search"] = finder("search") }
local panes = require("smelt.widgets.panes")
local FilePreview = require("smelt.widgets.file_preview")
local Header = require("smelt.chrome.header")
local Projects = require("smelt.widgets.projects")
local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local provider_rows = require("smelt.widgets.provider_rows")
local Surface = require("smelt.surface")

local active = false
local FILE_LIMIT = 500
-- Results on each side of the selection whose files stay loaded.
local NEAR = 2

smelt.keymap.scope("file_finder", {
  description = "/files and /search pickers",
  actions = {
    open         = "Open the selected result",
    close        = "Close the picker",
    next_project = "Show the next project, or all of them",
    prev_project = "Show the previous project, or all of them",
  },
  keys = {
    { "", "<CR>",  "open"         },
    { "", "<Esc>", "close"        },
    { "", "<C-c>", "close"        },
    { "", "<M-j>", "next_project" },
    { "", "<M-k>", "prev_project" },
  },
})

-- A /files result: the directory muted, the name in the normal color, cut
-- from the left so the name stays in view. Keep the optional icon visible.
local function file_row(item, width, highlight)
  item = files.picker(item)
  local spec = { { text = item.label, flex = true, cut = "left", highlight = highlight } }
  if item.description then spec[2] = { text = item.description, min = 60, style = { fg = "Comment" } } end
  local cells = spans.cells(math.max(1, width - smelt.text.width(item.prefix or "")), spec)
  -- Highlighting may split either side of the last slash into several runs.
  local in_dir = false
  for i = #cells, 1, -1 do
    local part = cells[i]
    if part.style == "SmeltMatch" then
      in_dir = in_dir or part.text:find("/", 1, true)
    elseif not part.style then
      local dir, name = part.text:match("^(.*/)(.*)$")
      if dir and not in_dir then
        if name ~= "" then table.insert(cells, i + 1, { text = name, style = item.label_style }) end
        part.text, in_dir = dir, true
      end
      part.style = in_dir and { fg = "Comment" } or item.label_style
    end
  end
  if item.prefix then table.insert(cells, 1, { text = item.prefix, style = item.prefix_style }) end
  return { spans = cells }
end

-- `first`, the target of result `index`, then the targets `target_at`
-- gives for the results up to `NEAR` away, nearest first.
local function neighbors(target_at)
  local previous, direction = nil, 1
  return function(first, index)
    if previous and previous ~= index then direction = index > previous and 1 or -1 end
    previous = index
    local targets = { first }
    for distance = 1, NEAR do
      local ahead, behind = index + direction * distance, index - direction * distance
      if ahead > 0 then targets[#targets + 1] = target_at(ahead) end
      if behind > 0 then targets[#targets + 1] = target_at(behind) end
    end
    return targets
  end
end

-- The projects a picker can narrow to: none for a standalone picker, which
-- searches one directory, and only repositories when it lists tracked files.
local function attached(opts)
  local projects = {}
  if opts.standalone then return projects end
  for _, project in ipairs(smelt.workspace.projects()) do
    if project.git or not opts.tracked then projects[#projects + 1] = project end
  end
  return projects
end

-- The overlay both pickers share: results above a query input, and a
-- preview of the selected file (see `smelt.widgets.finder`). `spec` supplies
-- the behaviour: `query(text)`, `move(delta)`, `selected()`, `submit()`,
-- `close()` and an optional `layout()` run before the list paints at a new
-- height, plus the results window `list_win`, the `list_width` beside the
-- preview, the `title`, the `projects` to switch between with `rescope()`
-- run after a switch, whether it is `standalone` and the initial query
-- `text`. `ui.count(text)` sets the count right of the query, and `ui.root()`
-- is the project to search, or nil for all of them.
local function shell(spec)
  local ui = { closed = false }

  local input = smelt.input.new({ text = spec.text, placeholder = spec.placeholder }):win()
  local count_buf = smelt.buf.new({ readonly = true })
  count_buf:set_lines({ "" })
  local count_win = smelt.win.new(count_buf, {
    surface = "inert", wrap = false, scrollbar = false,
    pad_right = 1, style = "Comment", focus_on_click = input,
  })
  local count_size = smelt.ui.sizer(1, 1)
  function ui.count(label)
    if count_buf:line(1) == label then return end
    count_buf:set_lines({ label })
    count_size:set_size(smelt.text.width(label) + 1, 1)
  end
  -- The previewed target first, then its neighbors (see `FilePreview:show`).
  local shown = {}
  local surface = Surface.new((spec.name:gsub("^smelt%.", "")), spec.standalone)
  local projects = Projects.new(spec.projects, { all = true, changed = function()
    surface:invalidate()
    spec.rescope()
  end })

  function ui.root()
    local project = projects:current()
    return project and project.root
  end

  local header = Header.new(surface, {
    title = spec.title,
    projects = projects,
    hints = function()
      local actions = {}
      if shown[1] then actions[1] = { action = "open" } end
      if projects:several() then actions[#actions + 1] = { action = "next_project", label = "project" } end
      actions[#actions + 1] = panes.KEYS
      return actions
    end,
  })

  ui.list_win = spec.list_win
  local preview = smelt.win.new(smelt.buf.new({ readonly = true }), {
    name = spec.name .. ".preview", surface = "selectable_text", wrap = false, scrollbar = true, gutter = "line_numbers",
  })
  local file_preview = FilePreview.new(preview)
  local on_select, selected = smelt.ui.selection()
  -- Show `targets[1]` and keep the others ready (see `FilePreview:show`).
  function ui.preview(targets)
    local changed = (shown[1] == nil) ~= (targets[1] == nil)
    shown = targets
    if changed then header:render() end
    selected(targets[1])
    if preview:rect() then file_preview:show(targets) end
  end

  -- Keep the search alive beneath the file, including its query and cursor.
  function ui.edit(path, line, column)
    require("smelt.editor").open(path, {
      line = line, column = column,
      owner = { close = ui.close, standalone = surface.standalone, closed = function()
        if ui.closed then return end
        file_preview:forget()
        ui.preview(shown)
      end },
    })
  end

  local overlay
  function ui.close()
    if ui.closed then return end
    ui.closed, active = true, false
    file_preview:forget()
    header:close()
    spec.close()
    if overlay then overlay:close() end
    preview:close()
    count_win:close()
  end
  input:on("close", ui.close)

  -- End the picker because it cannot run, saying why.
  function ui.fail(reason)
    surface:fail(reason)
    ui.close()
  end

  input:scope("list.nav", smelt.list.nav(spec.move))
  local actions = {
    open = function() spec.submit() end, close = function() ui.close() end,
    next_project = function() projects:cycle(1) end, prev_project = function() projects:cycle(-1) end,
  }
  input:on("text_changed", function(event) spec.query((event and event.text) or "") end)
  input:on("submit", spec.submit)
  ui.list_win:on("submit", spec.submit)
  ui.list_win:on("selection_changed", spec.selected)
  for _, win in ipairs({ input, ui.list_win, preview }) do win:on("dismiss", ui.close) end

  overlay = finders[spec.name]({
    list = ui.list_win, input = input, preview = preview, on_select = on_select,
    count = smelt.ui.leaf(count_win, { size = count_size }),
    key = "file_finder", size = spec.list_width, name = spec.name,
    surface = surface, actions = actions,
    on_resize = function()
      if preview:rect() then file_preview:show(shown) else file_preview:forget() end
    end,
  })
  if spec.layout then
    ui.list_win:set_renderer(function() if not ui.closed then spec.layout() end end)
  end
  return ui
end

-- `opts.tracked` lists Git-tracked files only, `opts.query` starts the
-- search and `opts.standalone` fills the terminal.
local function open_files(opts)
  local tracked = opts.tracked
  local source = tracked and "git" or "workspace"
  local query, displayed_query = opts.query or ""
  local highlight
  local ui, list, poll, answers
  -- Enter was pressed before the rows of the query came.
  local submitted = false

  local function target_at(index)
    local item = list:visible()[index]
    return item and { path = smelt.path.join(item.root, item.path) }
  end

  local around = neighbors(target_at)
  local function show_selected()
    local index = list:cursor()
    local target = index and target_at(index)
    ui.preview(target and around(target, index) or {})
  end

  local function submit()
    submitted = displayed_query ~= query
    if submitted then return end
    local item = list:selected()
    if not item then return end
    if not tracked then smelt.files.accept(item) end
    ui.edit(smelt.path.join(item.root, item.path))
  end

  local function show(ranked, reset)
    local visible = list:visible()
    if not reset and #ranked == #visible then
      local same = true
      for i, item in ipairs(ranked) do
        if visible[#ranked - i + 1].id ~= item.id then same = false; break end
      end
      if same then return end
    end
    local items = {}
    for i = #ranked, 1, -1 do items[#items + 1] = ranked[i] end
    if reset or list:selected() == nil then
      list:set_items(items)
      list:set_cursor(#items)
      ui.list_win:set_scroll("tail")
    else
      list:set_items(items, { key = function(item) return item.id end })
    end
    show_selected()
  end

  local function refilter(reset)
    local result = smelt.files.search(query, {
      cwd = ui.root(), source = source, limit = FILE_LIMIT, include_dirs = false,
    })
    if result.status == "error" then
      ui.fail(result.message or "cannot search files")
      return
    end
    -- Check pending results next frame. Once settled, only refresh for
    -- filesystem changes, including rescans of unwatched roots.
    if poll then poll:remove() end
    local delay = provider_rows.is_loading(result) and 16 or 1000
    poll = smelt.timer.after(delay, function() if not ui.closed then refilter(false) end end)
    if provider_rows.should_keep_stale_rows(result, result.items, list:visible()) then return end
    -- Custom providers can supply a single root for the whole result.
    for _, item in ipairs(result.items) do
      item.root = item.root or result.root or smelt.os.cwd()
      item.id = item.id or smelt.path.join(item.root, item.path)
    end
    ui.count(result.total_matched == result.total_files and string.format("%d %s", result.total_files, result.total_files == 1 and "file" or "files")
      or string.format("%d of %d", result.total_matched, result.total_files))
    local answered = result.answers or query
    if displayed_query ~= answered then
      displayed_query, highlight, reset = answered, search.path(answered), true
    end
    show(result.items, reset)
    if submitted then submit() end
  end

  list = smelt.list.new({
    surface = "list_inert",
    items = {},
    render = function(item, width) return file_row(item, width, highlight) end,
    anchor = "bottom",
    empty_text = "no matching files",
    hide_cursor = true,
  })
  ui = shell({
    name = "smelt.files",
    title = tracked and "tracked files" or "files",
    placeholder = tracked and "find tracked files" or "find files",
    standalone = opts.standalone,
    list_win = list:win(),
    text = query,
    projects = attached(opts),
    rescope = function() displayed_query = nil; refilter(true) end,
    query = function(text) query, submitted = text, false; refilter(true) end,
    move = function(delta) list:move_cursor(delta); show_selected() end,
    selected = show_selected,
    submit = submit,
    close = function()
      if poll then poll:remove() end
      if answers then answers:remove() end
    end,
  })
  answers = smelt.signal.on("search_answers", function() if not ui.closed then refilter(false) end end)
  refilter(true)
end

-- Takes the options of `open_files`, and `opts.regex` to read the query as
-- a regular expression.
local function open_search(opts)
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
    surface = "list_inert", kind = "list", hide_cursor = true,
    pad_left = frame.PAD, pad_right = frame.PAD,
  })

  local function height() return (ui.list_win:rect() or {}).height or 0 end

  local function selected_item()
    if not shown then return nil end
    return shown:item(ui.list_win:cursor() or 1)
  end

  local function target(item)
    return { path = smelt.path.join(item.root, item.path), line = item.line, query = query, regex = opts.regex }
  end

  local function target_at(index)
    local row = shown:row(index)
    local item = row and shown:item(row)
    return item and target(item)
  end

  local around = neighbors(target_at)
  local function show_selected()
    local item = selected_item()
    if item then selected = item.index end
    ui.preview(item and around(target(item), item.index) or {})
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
      return notice("type to search")
    end
    local err
    search, err = smelt.files.grep(query, {
      cwd = ui.root(), source = source, regex = opts.regex, reverse = true,
      icons = smelt.settings.file_icons
        and { colors = smelt.settings.file_icon_colors, light = smelt.theme.current().light } or nil,
    })
    if not search then
      ui.count("")
      return notice(err or "cannot search")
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
      label = string.format("%s %s %d%%", label, glyphs.sep, math.floor(100 * progress.files_searched / progress.files_total))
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
      notice("no matches")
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
    ui.edit(smelt.path.join(item.root, item.path), item.line, item.column)
  end

  ui = shell({
    name = "smelt.search",
    title = opts.regex and "regex search" or "search",
    placeholder = (opts.regex and "regex search " or "search ") .. (opts.tracked and "tracked files" or "files"),
    standalone = opts.standalone,
    list_win = list_win,
    text = query,
    list_width = "55%",
    projects = attached(opts),
    rescope = function() start(); update() end,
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
    opts.standalone = standalone
    open(opts)
  end
end
local files, search = opener(open_files), opener(open_search)

-- Run the command `name`, which `open` shows here, in the smelt of the
-- session's machine if that is another one.
local function command(name, open)
  return function(ctx)
    if smelt.frontend.on_session_machine() then return open(options(ctx.args[1], ctx.flags)) end
    local argv = { "smelt", name }
    for flag, on in pairs(ctx.flags) do
      if on then argv[#argv + 1] = "--" .. flag end
    end
    argv[#argv + 1] = "--"
    argv[#argv + 1] = ctx.args[1]
    smelt.program.open(argv, { title = name, keep = "failed" })
  end
end

smelt.cmd.register("files", command("files", files),
  { description = "find workspace or Git-tracked files", spec = require("smelt.subcommands.files"), busy = "run" })
smelt.cmd.register("search", command("search", search),
  { description = "search workspace or Git-tracked file contents", spec = require("smelt.subcommands.search"), busy = "run" })
smelt.cli.on_command("files", function(args, flags) files(options(args[1], flags), true) end)
smelt.cli.on_command("search", function(args, flags) search(options(args[1], flags), true) end)
