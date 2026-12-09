-- `smelt.theme` is UiHost. Only attach the convenience loader when it exists.
if smelt.theme then
  local bundled = require("smelt.colorschemes._two_face")
  local registry = {
    {
      name = "default",
      module = "default",
      syntax = "Monokai Extended",
      detail = "Smelt default",
    },
  }
  for _, scheme in ipairs(bundled.schemes or {}) do
    registry[#registry + 1] = scheme
  end

  local function copy_scheme(scheme)
    if not scheme then return nil end
    return {
      name = scheme.name,
      module = scheme.module,
      syntax = scheme.syntax,
      light = scheme.light,
      detail = scheme.detail,
    }
  end

  local function resolve_scheme(name)
    for _, scheme in ipairs(registry) do
      if scheme.name == name or scheme.module == name then return scheme end
    end
    return nil
  end

  --- Return built-in colorschemes as `{ name, module, syntax, light, detail? }` rows.
  ---@type fun(): table[]
  function smelt.theme.list()
    local out = {}
    for i, scheme in ipairs(registry) do out[i] = copy_scheme(scheme) end
    return out
  end

  --- Return metadata for a built-in colorscheme by display name or module slug.
  ---@type fun(name: string): table?
  function smelt.theme.info(name)
    return copy_scheme(resolve_scheme(name))
  end

  local function deep_copy(value)
    if type(value) ~= "table" then return value end
    local out = {}
    for k, v in pairs(value) do out[k] = deep_copy(v) end
    return out
  end

  -- Return a fresh copy of colorscheme `name`'s ThemeSpec, by module slug or
  -- syntax theme name, for a plugin to change and pass to `smelt.theme.apply`.
  -- Changing the copy leaves the colorscheme itself as it was.
  ---@tier ui_host
  ---@type fun(name: string): smelt.theme.ThemeSpec
  function smelt.theme.spec(name)
    if type(name) ~= "string" or name == "" then
      error("smelt.theme.spec: expected a non-empty colorscheme name", 2)
    end
    local scheme = resolve_scheme(name)
    local module = scheme and scheme.module or name
    local spec = require("smelt.colorschemes." .. module)
    if type(spec) ~= "table" or type(spec.groups) ~= "table" then
      error("smelt.theme.spec: colorscheme `" .. name .. "` must return a ThemeSpec with a groups table", 2)
    end
    return deep_copy(spec)
  end

  -- Built-in session-color presets. Used by `/color`; user
  -- colorschemes can extend this list. Each entry is
  -- `{ name = string, detail = string, ansi = integer }`.
  smelt.theme.presets = smelt.theme.presets or {
    { name = "ember",    detail = "warm orange",     ansi = 208 },
    { name = "coral",    detail = "salmon pink",     ansi = 210 },
    { name = "rose",     detail = "soft pink",       ansi = 211 },
    { name = "gold",     detail = "warm yellow",     ansi = 220 },
    { name = "ice",      detail = "cool white-blue", ansi = 159 },
    { name = "sky",      detail = "light blue",      ansi = 117 },
    { name = "blue",     detail = "classic blue",    ansi = 69  },
    { name = "lavender", detail = "cool purple",     ansi = 147 },
    { name = "lilac",    detail = "warm purple",     ansi = 183 },
    { name = "mint",     detail = "soft green",      ansi = 115 },
    { name = "sage",     detail = "muted green",     ansi = 108 },
    { name = "silver",   detail = "grey",            ansi = 244 },
  }
end
