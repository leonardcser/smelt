-- Transcript navigation bars. The plugin supplies state and overlay placement.
local bars = require("smelt._bar")
local glyphs = require("smelt.chrome.glyphs")

-- The top bar names the user message above the view on the transcript's own
-- background; the bottom pill, raised, jumps back to the newest output.
local STYLES = {
  top = { fg = "Comment" },
  bottom = { fg = "Comment", bg = "SmeltScrollPillBg" },
}

local function new(kind)
  return bars.overlay({
    name = "smelt.scroll_pills." .. kind,
    style = STYLES[kind],
    win_opts = { surface = "inert" },
    on_press = function(ctx)
      if kind == "bottom" then smelt.transcript.follow_tail()
      elseif ctx.state.target then
        smelt.transcript.reveal(ctx.state.target, { align = "top", move_cursor = false })
      end
    end,
    sources = { { "label", {
      render = function(ctx)
        local text = ctx.state.label or ""
        if kind == "top" then
          local lead = " " .. glyphs.up .. " "
          local room = math.max(0, ctx.width - smelt.text.width(lead) - 2)
          text = lead .. smelt.text.fit(text, room, { suffix = glyphs.ell, pad = false })
          text = text .. string.rep(" ", math.max(0, ctx.width - smelt.text.width(text)))
        end
        return { text = text, selectable = false }
      end,
    } } },
  })
end

--- Transcript-anchored bars with a built-in `label` source. Sources, view
--- factories and press handlers receive ctx.state = { label, target?, view }.
---@tier ui_host
---@type { top: smelt.bar.Bar, bottom: smelt.bar.Bar }
smelt.transcript.pills = { top = new("top"), bottom = new("bottom") }
return smelt.transcript.pills
