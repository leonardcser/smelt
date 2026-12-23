--- Give one content source: `text`, `markdown`, `lines` or `buf`.
---@class smelt.ui.TextOpts
---@field text? string Plain text; newlines split rows.
---@field markdown? string Markdown source, rendered.
---@field lines? (string|smelt.Span[])[] | fun(): (string|smelt.Span[])[] Rows for `buf:set_lines`, or a function run once in a scoped task. Shows a loading row until it returns, or an error row on failure.
---@field buf? smelt.buf.Buf Live buffer the caller keeps updating.
---@field interactive? boolean Focusable with vim keys (when vim mode is on). Defaults to `false`.
---@field wrap? boolean Soft-wrap long rows. Defaults to `true`; pass `false` for pre-styled content at its intrinsic width.
---@field surface? string Window surface. Defaults to `"readonly_text"` when interactive, else `"selectable_text"`.
---@field pad_left? integer Left padding in cells. Defaults to 1.
---@field pad_right? integer Right padding in cells. Defaults to 1.

--- Build a read-only window from plain text, markdown, styled lines or a live buffer.
---@type fun(opts: smelt.ui.TextOpts?): smelt.win.Win
function smelt.ui.text(opts)
  opts = __smelt_internal.options("smelt.ui.TextOpts", opts)
  local buf = opts.buf
  if not buf then
    buf = smelt.buf.new({ mode = opts.markdown and "markdown" or nil, readonly = true })
    local lines = opts.lines
    if type(lines) == "function" then
      buf:set_source("loading…")
      smelt.spawn(function()
        local ok, err = pcall(function() buf:set_lines(lines()) end)
        if not ok then
          if type(err) == "table" and err.kind == "cancelled" then return end
          buf:set_source("unable to load: " .. tostring(err))
        end
        smelt.ui.invalidate()
      end)
    elseif lines then
      buf:set_lines(lines)
    elseif opts.markdown or opts.text then
      buf:set_source(opts.markdown or opts.text)
    end
  end
  local interactive = opts.interactive == true
  return smelt.win.new(buf, {
    surface = opts.surface or (interactive and "readonly_text" or "selectable_text"),
    vim_enabled = interactive and smelt.settings.vim or false,
    pad_left = opts.pad_left or 1,
    pad_right = opts.pad_right or 1,
    wrap = opts.wrap,
  })
end

local function title_span(span)
  if type(span) == "string" then return { text = span, style = { dim = true } } end
  local out = {}
  for k, v in pairs(span) do out[k] = v end
  out.style = smelt.style.merge(span.style or {}, { dim = true })
  return out
end

---@class smelt.ui.TitleOpts
---@field pad? boolean Add a space on each side.

--- Style a frame title like the built-in windows.
---@type fun(title: string|table, opts?: smelt.ui.TitleOpts): table|string|nil
function smelt.ui.title(title, opts)
  opts = __smelt_internal.options("smelt.ui.TitleOpts", opts)
  if title == nil or title == "" then return title end
  if type(title) == "string" or title.text then title = { title } end
  if #title == 0 then return title end
  local spans = {}
  if opts.pad then spans[1] = { text = " " } end
  for _, span in ipairs(title) do spans[#spans + 1] = title_span(span) end
  if opts.pad then spans[#spans + 1] = { text = " " } end
  return spans
end
