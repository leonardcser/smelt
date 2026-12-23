-- Slash commands that open a prompt-docked picker.

--- Options of `smelt.cmd.register_picker`.
---@class smelt.cmd.PickerOpts
---@field description? string Completion description.
---@field items? table[]|fun(): table[] Picker entries. With `stay_open`, a function runs again after each `on_enter`, so the picker shows toggles and edits.
---@field selected? integer|fun(): integer Initial 1-based row.
---@field args? string[] Completion arguments. Defaults to the labels of an `items` list.
---@field args_fn? fun(): string[] Live completion arguments. An error falls back to `args`.
---@field apply? fun(arg: string) Run instead of the picker when the command has an argument.
---@field prepare? fun() Runs once before the picker opens.
---@field on_select? fun(item: table) Runs on every move of the selection.
---@field on_enter? fun(item: table, index: integer) Accept an item.
---@field on_dismiss? fun() Runs when the picker closes without a choice.
---@field stay_open? boolean Keep the picker open after Enter.
---@field busy? "run"|"reject"|"queue_request"|"queue_command" What the command does during a turn. Defaults to `run`.
---@field startup_ok? boolean Whether the command may run before the session starts.
---@field headless? boolean Whether the command also runs without a terminal UI.
---@field control? boolean Whether a local controller may run the command.

local function report_picker_error(event, err)
  local msg = tostring(err)
  smelt.log.error("cmd.register_picker_callback_failed", { event = event, error = msg })
  smelt.notify.error("cmd.register_picker " .. event .. ": " .. msg)
end

local function safe_dismiss(fn)
  if not fn then return end
  local ok, err = pcall(fn)
  if not ok then report_picker_error("on_dismiss", err) end
end

local function run_picker(name, opts)
  local selected = opts.selected
  if type(selected) == "function" then selected = selected() end
  -- A command picker starts unfiltered; leftover draft text must not narrow it.
  smelt.prompt.set_text("")
  if opts.stay_open then
    -- The picker owns repeated actions and keeps the cursor on the acted row.
    smelt.picker.new({
      name       = name,
      placement  = "prompt_docked",
      items     = opts.items,
      selected  = selected,
      on_select = opts.on_select,
      on_enter  = function(item, idx)
        if opts.on_enter then
          local ok, err = pcall(opts.on_enter, item, idx)
          if not ok then
            report_picker_error("on_enter", err)
          end
        end
      end,
    }):wait()
    safe_dismiss(opts.on_dismiss)
    return
  end

  local items = type(opts.items) == "function" and opts.items() or opts.items
  if not items or #items == 0 then
    safe_dismiss(opts.on_dismiss)
    return
  end
  local r = smelt.picker.new({
    name      = name,
    placement = "prompt_docked",
    items     = items,
    selected  = selected,
    on_select = opts.on_select,
  }):wait()
  if not r then
    safe_dismiss(opts.on_dismiss)
    return
  end
  if r.action == "enter" and opts.on_enter then
    local ok, err = pcall(opts.on_enter, r.item, r.index)
    if not ok then
      report_picker_error("on_enter", err)
    end
  end
end

--- Register a slash command `name` that opens a prompt-docked picker when
--- called without arguments, or runs `opts.apply(arg)` when given one. Headless
--- and controlled calls need an argument and only use `apply`. Removing the
--- returned `Reg` unregisters the command.
---@type fun(name: string, opts: smelt.cmd.PickerOpts): smelt.Reg
function smelt.cmd.register_picker(name, opts)
  opts = __smelt_internal.options("smelt.cmd.PickerOpts", opts)
  local interactive = smelt.frontend.is_interactive()
  if interactive then smelt.ui.declare(name, { host = "picker" }) end

  local args = opts.args
  if not args and type(opts.items) == "table" then
    args = {}
    for i, it in ipairs(opts.items) do args[i] = it.label end
  end

  return smelt.cmd.register(name, function(ctx)
    local arg = ctx.args[1]
    if #ctx.args > 1 then error("/" .. name .. " expects one argument", 0) end
    if ctx.source == "control" or not interactive then
      if not opts.apply or not arg then error("/" .. name .. " requires an argument", 0) end
      return opts.apply(arg)
    end
    if arg and arg ~= "" then
      if opts.apply then opts.apply(arg) end
      return
    end
    if opts.prepare then opts.prepare() end
    run_picker(name, opts)
  end, {
    description = opts.description,
    headless = opts.headless,
    control = opts.control,
    args = args,
    args_fn = opts.args_fn,
    busy = opts.busy,
    startup_ok = opts.startup_ok,
  })
end
