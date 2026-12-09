if smelt and smelt.model then
  local function prefs() return smelt.state.persistent("model_preferred") end

  --- Return the model key stored for the named preference, such as `"title"`
  --- or `"compact"`, or `nil` when none is set.
  ---@see smelt.model.set_preferred
  ---@type fun(name: string): string?
  function smelt.model.preferred(name)
    return prefs()[name]
  end

  --- Store `key` as the model for the named preference; `nil` clears it.
  --- Bundled plugins such as title, compact and predict read their model
  --- with `preferred(name)`. Preferences survive Lua reloads.
  ---@type fun(name: string, key: string?)
  function smelt.model.set_preferred(name, key)
    prefs()[name] = key
  end
end
