-- `/skills` - show loaded skills and their source locations.

local NS_DIM = smelt.ns("smelt.skills.dim")

local function build_lines()
  local skills = smelt.skills.list()
  if #skills == 0 then
    return { "No skills loaded." }, {}
  end

  local lines = {}
  local dim_ranges = {}
  for i, skill in ipairs(skills) do
    local name = skill.name or ""
    local desc = skill.description or ""
    local location = skill.location or ""
    local title = name .. "  " .. location
    lines[#lines + 1] = title
    dim_ranges[#dim_ranges + 1] = { start = #name + 2, finish = #title }

    local description = desc
    lines[#lines + 1] = description
    dim_ranges[#dim_ranges + 1] = { start = 0, finish = #description }

    if i < #skills then
      lines[#lines + 1] = ""
      dim_ranges[#dim_ranges + 1] = { start = 0, finish = 0 }
    end
  end
  return lines, dim_ranges
end

require("smelt.viewer")("skills", "show loaded skills", function(buf)
  local lines, dim_ranges = build_lines()
  buf:set_lines(lines)
  for i, range in ipairs(dim_ranges) do
    if range.finish > range.start then
      buf:mark(NS_DIM, i, range.start, { end_col = range.finish, style = { dim = true } })
    end
  end
end)
