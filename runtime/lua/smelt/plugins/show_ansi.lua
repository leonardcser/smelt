-- Optional show_ansi tool: shows ANSI-colored text, from a file of program output or hand-written escapes.

-- Hand-written text spells ESC as `\e`, `\033` or `\x1b`.
local function decode(s)
  return (s:gsub("\\e", "\27"):gsub("\\033", "\27"):gsub("\\[xX]1[bB]", "\27"))
end

local function source_path(args)
  if args.text and args.text ~= "" then return nil end
  if args.path and args.path ~= "" then return args.path end
end

smelt.transcript.register_tool("show_ansi", {
  body = function(block)
    local fields = block.output and block.output.content_fields
    if not (fields and fields.ansi) then return nil end
    local text = smelt.layout.content(fields.ansi.content_id, { format = "text", ansi = true, style = "Normal" })
    return smelt.layout.gutter(text, { text = "  " })
  end,
})

smelt.tools.register({
  name = "show_ansi",
  description = "Show ANSI-colored text to the user. Pass `path` for program output saved with color "
    .. "forced (e.g. `cmd --color=always > /tmp/out.ansi`), or `text` with escapes written as `\\e[...m`. "
    .. "Leave the unused field empty. Non-empty `text` takes precedence. "
    .. "Only colors and styles render; cursor movement is ignored.",
  access = "read",
  paths = function(args)
    local path = source_path(args)
    return path and { path } or {}
  end,
  headless = false,
  parameters = {
    type = "object",
    properties = {
      path = { type = "string", description = "File to show" },
      text = { type = "string", description = "Text to show" },
    },
  },
  summary = function(args, ctx)
    local path = source_path(args)
    return path and smelt.tools.path_summary(path, ctx) or ""
  end,
  execute = function(args)
    local path = source_path(args)
    local text = args.text
    if path then
      local err
      text, err = smelt.fs.read(smelt.path.resolve(path))
      if not text then return { content = tostring(err), is_error = true } end
    elseif text then
      text = decode(text)
    end
    if not text or text == "" then
      return { content = "nothing to show: pass `path` or `text`", is_error = true }
    end
    return { content = "shown to the user", display_content = { ansi = text } }
  end,
})
