-- Optional terminal desktop notification when an agent turn ends. Disabled by
-- default; enable persistently with `smelt.settings.notifications.turn_end = true`
-- or temporarily with `/notify`.

local notifications = require("smelt.notifications")

local function preferred_label()
  local info = smelt.session.info()
  local title = smelt.text.trim(info.title or "")
  if title ~= "" then return title end

  local slug = smelt.text.trim(info.slug or "")
  if slug ~= "" then return slug end

  slug = smelt.text.trim(smelt.signal.get("task_label") or "")
  if slug ~= "" then return slug end

  return ""
end

local function notification_message()
  local label = preferred_label()
  if label == "" then return "smelt turn complete" end
  return smelt.text.truncate("smelt turn complete: " .. label, 160)
end

smelt.events.on("turn_end", function(payload)
  if not notifications.consume_turn_end(payload) then return end
  notifications.send(notification_message())
end)
