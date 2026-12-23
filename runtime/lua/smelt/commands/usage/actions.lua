-- Dialog actions survive closing and reopening the view. Reports and
-- refresh policy belong to the session, including reads from controllers.
local M = {}
local actions = {}

function M.account(provider)
  local scope = smelt.auth.usage_scope(provider)
  local id = provider .. "\0" .. (scope or "")
  actions[id] = actions[id] or { provider = provider, scope = scope, subscribers = {} }
  return actions[id]
end

local function notify(key)
  for callback in pairs(key.subscribers) do
    local ok, err = pcall(callback, M.get(key))
    if not ok then
      smelt.log.warn("usage_cache_subscriber_failed", { error = tostring(err) })
      key.subscribers[callback] = nil
    end
  end
end

--- Subscribe `callback(snapshot)` to updates for `key`.
function M.subscribe(key, callback)
  key.subscribers[callback] = true
end

--- Unsubscribe a previously registered callback.
function M.unsubscribe(key, callback)
  key.subscribers[callback] = nil
end

function M.get(key)
  if key ~= M.account(key.provider) then return {} end
  local status = smelt.auth.usage_status(key.provider)
  local credits = status.report and status.report.reset_credits
  if credits and credits.count == 0 then key.request_ids = nil end
  -- Cover the gap between scheduling a coroutine and starting its host call.
  if key.refreshing or key.redeeming then
    status.fresh, status.due = false, false
    status.refreshing, status.redeeming = key.refreshing, key.redeeming
  end
  return status
end

function M.refresh(key, force)
  local status = M.get(key)
  if status.refreshing or status.redeeming or not (force or status.due) then return end
  key.refreshing = true
  notify(key)
  smelt.spawn(function()
    if key == M.account(key.provider) then
      local ok, report, err = pcall(smelt.auth.managed_usage, key.provider)
      if not ok or not report then smelt.log.warn("usage_fetch_failed", { error = tostring(ok and err or report) }) end
    end
    key.refreshing = nil
    notify(key)
  end)
end

--- Serialize credit redemption per account. `credit_id` names the reset to
--- spend, or nil when every credit is alike. Each credit keeps its request id
--- after uncertain failures, so a retry never spends twice.
function M.redeem(key, credit_id, redeem_fn, done)
  if not M.get(key).fresh then return end
  local slot = credit_id or ""
  local request_ids = key.request_ids or {}
  request_ids[slot] = request_ids[slot]
    or string.format("smelt-%d-%d", smelt.time.now_ms(), math.random(100000000, 999999999))
  key.redeeming, key.request_ids = true, request_ids
  notify(key)
  smelt.spawn(function()
    local ok, message, err = pcall(redeem_fn, request_ids[slot])
    if not ok then err, message = tostring(message), nil end
    key.redeeming = nil
    if message then request_ids[slot] = nil end
    notify(key)
    done(message, err)
  end)
end

return M
