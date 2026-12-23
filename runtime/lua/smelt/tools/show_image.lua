-- Built-in show_image tool. Displays an image file inline in the transcript: full-resolution
-- Kitty graphics when the terminal supports them, colored half-blocks otherwise. The tool
-- keeps a display snapshot and the original, so the transcript and the image viewer show what
-- the user saw even after the file changes.

local transcript_defaults = require("smelt.transcript.defaults")

smelt.transcript.register_tool("show_image", {
  body = function(block, ctx)
    local output = block.output
    if not output then return nil end
    local snapshot = output.content_fields and output.content_fields.image
    local meta = output.metadata or {}
    if transcript_defaults.child_failed(block) or not snapshot then
      return transcript_defaults.render_tool_output_tail(output, ctx)
    end
    return smelt.layout.image(snapshot.content_id, { label = meta.label, source = meta.path })
  end,
})

smelt.tools.register({
  name = "show_image",
  description = "Show an image to the user (PNG, JPEG, GIF, WebP, BMP). To inspect it yourself, use read_file.",
  access = "read",
  paths = function(args)
    return { args.file_path or "" }
  end,
  headless = false,
  parameters = {
    type = "object",
    properties = {
      file_path = {
        type = "string",
        description = "Absolute path.",
      },
    },
    required = { "file_path" },
  },
  summary = function(args, ctx)
    return smelt.tools.path_summary(args.file_path or "", ctx)
  end,
  execute = function(args)
    local given = args.file_path or ""
    if given == "" then
      return { content = "missing required parameter: file_path", is_error = true }
    end
    local path = smelt.path.resolve(given)

    local snapshot, err = smelt.image.display_snapshot(path)
    if not snapshot then
      return { content = "cannot display " .. path .. ": " .. tostring(err), is_error = true }
    end

    return {
      content = "displayed " .. path .. " to the user",
      display_content = { image = snapshot.data, original = snapshot.original },
      metadata = {
        path = path,
        label = string.format("[image: %s %dx%d]", smelt.image.label_from_path(path),
          snapshot.width, snapshot.height),
      },
    }
  end,
})
