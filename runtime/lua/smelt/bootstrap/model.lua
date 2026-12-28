if smelt and smelt.model then
  local home = __smelt_internal.remote.home
  local preferences = require("smelt.model_preferences")

  --- Return the model key stored for the named preference, such as `"title"`
  --- or `"compact"`, or `nil` when none is set.
  ---@see smelt.model.set_preferred
  ---@type fun(name: string): string?
  function smelt.model.preferred(name)
    return preferences.get(name)
  end
  home("model.preferred", "session")

  --- Store `key` as the model for the named preference; `nil` clears it.
  --- Bundled plugins such as title, compact and predict read their model
  --- with `preferred(name)`. Preferences survive Lua reloads.
  ---@type fun(name: string, key: string?)
  function smelt.model.set_preferred(name, key)
    preferences.set(name, key)
  end
  home("model.set_preferred", "change")
end
