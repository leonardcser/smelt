-- Stand in for the host's account-scoped usage snapshot. The tests control
-- expiry explicitly; provider freshness and coalescing are tested in Rust.
local auth = smelt.auth
local status, scope
function auth.usage_status(provider)
  if not status or scope ~= auth.usage_scope(provider) then return { due = true } end
  local copy = {}
  for k, v in pairs(status) do copy[k] = v end
  return copy
end
local fetch = auth.managed_usage
function auth.managed_usage(provider)
  local current = auth.usage_scope(provider)
  local previous = auth.usage_status(provider)
  local report, err = (smelt.__fetch or fetch)(provider)
  if current ~= auth.usage_scope(provider) then return nil, "changed account" end
  scope = current
  status = { report = report or previous.report, fresh = report ~= nil, error = err }
  return report, err
end
function smelt.__expire()
  status.fresh, status.due = false, true
end
