-- Shows the question `choice`: a subject and a list of actions to pick from.

local choices = require("smelt.widgets.choices")

smelt.question.on("choice", function(data) return choices.choose(data) end)
