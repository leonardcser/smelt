-- Tool helpers: `smelt.tools.call`, native tool definitions and path summaries.

local internal = __smelt_internal

--- Call MCP tool `name` from within `execute` and wait for its result.
--- Cancelling the calling tool cancels the call.
---@type fun(name: string, args?: table): { content: string, is_error: boolean }
function smelt.tools.call(name, args)
  return smelt.task.external(function(id)
    internal.tools.__send_call(id, name, args or {})
  end)
end

-- The definition of the tool that Rust implements as `name`, for a bundled
-- module to give a summary and register. A shell command may start sessions
-- within `ctx.sessions`.
function internal.tools.native(name)
  local def = assert(internal.tools.__builtin(name))
  def.access = function(args) return internal.tools.__builtin_access(name, args) end
  def.paths = function(args) return internal.tools.__builtin_paths(name, args) end
  if def.prepares then
    def.prepare = function(args)
      return smelt.task.external(function(id) internal.tools.__start_builtin_prepare(id, name, args) end)
    end
    def.preflight = function(_, prepared) return prepared and prepared.err end
  end
  def.prepares = nil
  def.execute = function(args, ctx)
    local prepared = ctx and ctx.prepared
    if prepared and prepared.err then prepared = nil end
    return smelt.task.external(function(id)
      internal.tools.__start_builtin_call(id, name, args, prepared, ctx and ctx.call_id, ctx and ctx.sessions)
    end)
  end
  return def
end

---@class smelt.tools.PathSummaryOpts
---@field prefix? string Text before a path that shows.
---@field suffix? string Text after a path that shows.

--- Format a path for a tool summary. During argument streaming, paths that may
--- collapse to the current working directory or home directory return an empty
--- string; once final, all paths use `smelt.path.display`.
---@type fun(path: string, ctx?: { final: boolean }, opts?: smelt.tools.PathSummaryOpts): string
function smelt.tools.path_summary(path, ctx, opts)
  path = path or ""
  opts = internal.options("smelt.tools.PathSummaryOpts", opts)
  local shown
  if ctx == nil or ctx.final then
    shown = smelt.path.display(path)
  else
    shown = internal.path.__display_streaming(path)
  end
  if shown == "" then return "" end
  return (opts.prefix or "") .. shown .. (opts.suffix or "")
end
