-- /version - the running smelt build and whether a newer release is known.
--
-- The version matches `smelt --version` (both read `smelt.build.display`,
-- the canonical identity built by crates/tui/build.rs from `git describe`);
-- the build target and commit date complete what a bug report needs, and
-- `y` copies all of it.

local glyphs = require("smelt.chrome.glyphs")
local rows = require("smelt.widgets.rows")

local TARGET = smelt.ui.declare("version")

smelt.keymap.scope("version", {
  description = "Version",
  extends = "dialog.view",
  actions = {
    changelog = "Show release notes",
    upgrade   = "Install the newest release",
    copy      = "Copy the build identity",
  },
  keys = {
    { "n", "c", "changelog" },
    { "n", "u", "upgrade" },
    { "n", "y", "copy" },
  },
})

local function display()
  local b = smelt.build or {}
  if b.display and b.display ~= "" then return b.display end
  return "v" .. tostring(b.version or "?")
end

-- The newest release the upgrade checks reported, when it is not running.
local function newer()
  local upgrade = smelt.state.get("upgrade")
  local check = upgrade.check
  if check and check.update then return check.latest end
  local status = upgrade.snapshot and upgrade.snapshot.status
  if status and status.stage == "available" then return status.target end
end

local function identity()
  local b = smelt.build or {}
  local extras = {}
  if b.target and b.target ~= "" and b.target ~= "unknown" then extras[#extras + 1] = b.target end
  if b.date then extras[#extras + 1] = b.date end
  local label = "smelt " .. display()
  if #extras > 0 then label = label .. " (" .. table.concat(extras, ", ") .. ")" end
  return label
end

local function lines(width)
  local b = smelt.build or {}
  local out = {}
  local latest = newer()
  rows.add(out, rows.kv(width, "version", display()))
  if latest then
    rows.add(out, rows.kv(width, "latest", {
      { text = latest },
      { text = " " .. glyphs.up .. " available", style = { fg = "SmeltSuccess" } },
    }))
  end
  if b.target and b.target ~= "" and b.target ~= "unknown" then rows.add(out, rows.kv(width, "target", b.target)) end
  local commit = {}
  if b.sha then commit[#commit + 1] = b.sha end
  if b.date then commit[#commit + 1] = b.date:sub(1, 10) end
  if #commit > 0 then rows.add(out, rows.kv(width, "commit", table.concat(commit, " " .. glyphs.sep .. " "))) end
  local mode = smelt.settings.autoupgrade or "auto"
  rows.add(out, rows.kv(width, "upgrades", mode == "off" and "off" or (mode .. " " .. glyphs.sep .. " " .. (smelt.settings.autoupgrade_channel or "stable"))))
  return out
end

smelt.cmd.register("version", function()
  local win = rows.body(lines)
  smelt.dialog.new({
    name = TARGET,
    kind = "view",
    height = "fit",
    title = "version",
    context = (smelt.build or {}).release and "release" or "source build",
    hints = function()
      if newer() then return { { "u", "upgrade" }, { "c", "changelog" }, { "f1", "keys" } } end
      return { { "c", "changelog" }, { "y", "copy" }, { "f1", "keys" } }
    end,
    panels = { { win, height = "fit" } },
    focus = win,
    scope = "version",
    actions = {
      changelog = function(dialog)
        dialog:close()
        smelt.cmd.run("changelog")
      end,
      upgrade = function(dialog)
        if not newer() then return false end
        dialog:close()
        smelt.cmd.run("upgrade")
      end,
      copy = function()
        smelt.clipboard.write(identity())
        smelt.notify.success("build identity copied", "version")
      end,
    },
  })
end, { description = "show the running smelt build identity" })
