-- Row helpers for async search providers used by completers and prompt
-- pickers. A provider returns `{ items, searching?, scanning?, message?, status? }`
-- or a plain row list. Loading messages are caller-controlled so UIs can delay
-- them or keep stale rows.

local M = {}

-- True when a provider or normalized result is still loading.
function M.is_loading(result)
  return type(result) == "table"
    and (result.scanning == true or result.searching == true or result.loading == true)
    or false
end

-- Normalize a provider result or plain row list into `{ rows, result?, loading }`.
-- `opts.show_message` shows the result message while loading, and
-- `opts.loading_message` stands in for a loading result without one.
function M.normalize(result, opts)
  opts = opts or {}
  local is_provider = type(result) == "table" and result.items ~= nil
  local rows = is_provider and (result.items or {}) or (result or {})
  local loading = M.is_loading(result)
  local message = is_provider and (result.message or (loading and opts.loading_message))
  if is_provider and #rows == 0 and message and (opts.show_message or not loading) then
    rows = { { label = message, description = result.status, _synthetic = true } }
  end
  return { rows = rows, result = is_provider and result or nil, loading = loading }
end

-- The stable identity key used to preserve selection across provider refreshes.
function M.item_key(item)
  if type(item) == "string" then return item end
  if not item then return nil end
  return item.id or item.path or item.insert_text or item.label
end

local function has_real_rows(rows)
  for _, row in ipairs(rows or {}) do
    if not row._synthetic then return true end
  end
  return false
end

local function synthetic_only(rows)
  local list = rows or {}
  return #list == 1 and list[1]._synthetic == true
end

-- Keep stale rows visible while a provider is loading an empty or synthetic
-- refresh, instead of flashing to a status row.
function M.should_keep_stale_rows(result, rows, current_rows)
  local list = rows or {}
  return M.is_loading(result)
    and (#list == 0 or synthetic_only(list))
    and has_real_rows(current_rows)
end

-- The 1-based row position for a stable item key.
local function position_of_key(rows, key)
  if not key then return nil end
  for i, item in ipairs(rows or {}) do
    if M.item_key(item) == key then return i end
  end
  return nil
end

-- Select the fallback row unless stable-key preservation succeeds.
function M.select_row(rows, old_key, preserve, fallback)
  fallback = fallback or 1
  if preserve then
    return position_of_key(rows, old_key) or fallback
  end
  return fallback
end

return M
