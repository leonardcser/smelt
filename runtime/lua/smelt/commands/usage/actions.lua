-- The plan usage of the account signed in at each provider. The session holds
-- the reports, so reading one takes a task. An account outlives the view, and
-- so do its running requests.
local M = {}
local accounts = {}

--- The account of `provider`. `account.scope` names the login it was last read
--- for, and changes when the user signs in as someone else.
function M.account(provider)
  accounts[provider] = accounts[provider] or { provider = provider, status = {}, subscribers = {} }
  return accounts[provider]
end

local function notify(account)
  for callback in pairs(account.subscribers) do
    local ok, err = pcall(callback)
    if not ok then
      smelt.log.warn("usage_subscriber_failed", { error = tostring(err) })
      account.subscribers[callback] = nil
    end
  end
end

--- Call `callback()` whenever `M.get(account)` changes.
function M.subscribe(account, callback)
  account.subscribers[callback] = true
end

function M.unsubscribe(account, callback)
  account.subscribers[callback] = nil
end

--- What `smelt.auth.usage_status` said last, empty before that.
function M.get(account)
  local status = account.status
  if not (account.fetching or account.redeeming) then return status end
  return {
    report = status.report, error = status.error,
    refreshing = account.fetching, redeeming = account.redeeming,
  }
end

-- Read what the session knows of `account`. Yields.
local function read(account)
  local scope = smelt.auth.usage_scope(account.provider)
  local status = smelt.auth.usage_status(account.provider)
  local credits = status.report and status.report.reset_credits
  if scope ~= account.scope or (credits and credits.count == 0) then account.request_ids = nil end
  account.scope, account.status = scope, status
end

--- Read the usage of `account`, and fetch it if it is due or with `force`.
function M.refresh(account, force)
  account.forced = account.forced or force
  if account.reading then return end
  account.reading = true
  smelt.spawn(function()
    local ok, err = pcall(function()
      read(account)
      local status = M.get(account)
      if status.refreshing or status.redeeming or not (account.forced or status.due) then return end
      account.fetching = true
      notify(account)
      local report, failure = smelt.auth.managed_usage(account.provider)
      if not report then smelt.log.warn("usage_fetch_failed", { error = tostring(failure) }) end
      read(account)
    end)
    if not ok then smelt.log.warn("usage_fetch_failed", { error = tostring(err) }) end
    account.reading, account.fetching, account.forced = nil, nil, nil
    notify(account)
  end)
end

--- Spend a reset of `account`. `credit_id` names the reset, or is nil when
--- every one is alike. Each keeps its request ID after an uncertain failure,
--- so a retry never spends two. Reports to `done(message, err)`.
function M.redeem(account, credit_id, done)
  if not M.get(account).fresh then return end
  local slot = credit_id or ""
  local request_ids = account.request_ids or {}
  request_ids[slot] = request_ids[slot]
    or string.format("smelt-%d-%d", smelt.time.now_ms(), math.random(100000000, 999999999))
  account.redeeming, account.request_ids = true, request_ids
  notify(account)
  smelt.spawn(function()
    local ok, message, err = pcall(smelt.auth.redeem_usage_reset, account.provider, {
      scope = account.scope, request_id = request_ids[slot], credit_id = credit_id,
    })
    if not ok then err, message = tostring(message), nil end
    account.redeeming = nil
    if message then request_ids[slot] = nil end
    notify(account)
    done(message, err)
  end)
end

return M
