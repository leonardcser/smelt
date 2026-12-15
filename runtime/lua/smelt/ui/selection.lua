-- Picker and preview listeners belong to their source's construction scope.
return function()
  local listeners, current, ready = {}, nil, false
  local function subscribe(fn)
    assert(type(fn) == "function", "on_select expects a function")
    local key = {}
    listeners[key] = fn
    local reg = smelt.reg.new(function() listeners[key] = nil end)
    if ready then fn(current) end
    return reg
  end
  local function select(item)
    current, ready = item, true
    for _, fn in pairs(listeners) do
      local ok, err = pcall(fn, current)
      if not ok then smelt.notify.error("preview selection: " .. tostring(err)) end
    end
  end
  return subscribe, select
end
