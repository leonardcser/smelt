smelt.cmd.register("tip", function()
  local tip = require("smelt.tips")._random_tip()
  if not tip then
    smelt.notify.info("no tips available")
    return
  end
  local key = (tip.key or "") ~= "" and (tip.key .. ": ") or ""
  smelt.notify.info("tip: " .. key .. tip.text)
end, { description = "show a discovery tip" })
