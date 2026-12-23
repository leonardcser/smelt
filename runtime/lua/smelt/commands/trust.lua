-- /trust - record the SHA-256 hash of `<cwd>/.smelt/` so smelt loads it on startup.
-- Edits invalidate the hash and require re-running /trust.

local glyphs = require("smelt.chrome.glyphs")

local SHOWN = 4

local function mark()
  local ok, hash = pcall(smelt.trust.mark)
  if not ok then
    smelt.notify.error("trust: " .. tostring(hash))
    return
  end
  smelt.notify.success("project trusted: " .. hash:sub(1, 12) .. "; restart to load .smelt/")
end

-- The entries of `.smelt/` the user is about to trust, as muted rows.
local function content_lines(dir)
  local entries = smelt.fs.read_dir(dir) or {}
  table.sort(entries, function(a, b) return a.path < b.path end)
  local lines = {}
  for i, entry in ipairs(entries) do
    if i > SHOWN then
      lines[#lines + 1] = { { text = glyphs.more .. (#entries - SHOWN) .. " more", style = { fg = "Comment" } } }
      break
    end
    local name = entry.path:match("([^/]+)$") or entry.path
    lines[#lines + 1] = { { text = ".smelt/" .. name .. (entry.kind == "dir" and "/" or ""), style = { fg = "Comment" } } }
  end
  return lines
end

smelt.cmd.register("trust", function()
  local status = smelt.trust.status()
  if status == "no_content" then
    smelt.notify.info("no .smelt/ content under this project; nothing to trust")
    return
  end
  if status == "trusted" then
    mark()
    return
  end
  local cwd = smelt.os.cwd()
  local lines = { "load .smelt/ on every start?", { { text = "its Lua runs with your permissions", style = { fg = "Comment" } } } }
  local files = content_lines(cwd .. "/.smelt")
  if #files > 0 then lines[#lines + 1] = "" end
  for _, line in ipairs(files) do lines[#lines + 1] = line end
  require("smelt.modal").open({
    title = "trust project",
    context = cwd:match("([^/]+)$") or cwd,
    lines = lines,
    actions = { { label = "trust", value = "trust" }, { label = "cancel", value = "cancel" } },
    on_submit = function(value)
      if value == "trust" then mark() end
    end,
  })
end, {
  description       = "trust the current project's .smelt/ content",
  startup_ok = true,
})
