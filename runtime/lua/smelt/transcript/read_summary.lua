-- One line for a file read: the path and the lines it covers.

local DEFAULT_LINE_LIMIT = 2000

local function range_display(args, lines)
  local has_offset = args.offset ~= nil
  local has_limit = args.limit ~= nil
  local offset = math.max(1, math.floor(tonumber(args.offset) or 1))
  local limit = tonumber(args.limit)
  if limit and limit > 0 then
    limit = math.floor(limit)
  else
    limit = DEFAULT_LINE_LIMIT
  end

  local reached_limit = lines ~= nil and lines >= limit
  if not has_offset and not has_limit and not reached_limit then return "" end
  if limit == DEFAULT_LINE_LIMIT and not reached_limit then
    return has_offset and (":" .. tostring(offset)) or ""
  end
  return ":" .. tostring(offset) .. "-" .. tostring(offset + limit - 1)
end

--- The label of a read with `args`. `lines` is how many lines came back, once
--- the read is done.
---@param args { file_path?: string, offset?: integer, limit?: integer }
---@param lines? integer
---@param ctx? { final: boolean }
---@return string
return function(args, lines, ctx)
  return smelt.tools.path_summary(args.file_path or "", ctx, { suffix = range_display(args, lines) })
end
