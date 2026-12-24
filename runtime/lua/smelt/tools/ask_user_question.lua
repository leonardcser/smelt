-- Built-in ask_user_question tool. Sequential; blocks the LLM turn until the
-- user replies. Each UI that shows the session shows the questions, as the
-- question `ask_user_question` with `{ questions }`. The answer has one
-- `{ selected, other? }` per question: the labels the user picked, and what
-- they wrote instead or in addition.

local answers = require("smelt.answers")

smelt.tools.register({
  name = "ask_user_question",
  description = "Ask the user for preferences, instruction clarification, or implementation decisions.",
  execution_mode = "sequential",
  headless = false,
  asks = true,
  access = "read",
  parameters = {
    type = "object",
    properties = {
      questions = {
        type = "array",
        minItems = 1,
        maxItems = 4,
        items = {
          type = "object",
          properties = {
            question = { type = "string" },
            header = { type = "string", description = "Max 12 characters." },
            options = {
              type = "array",
              minItems = 2,
              maxItems = 4,
              description = "An 'Other' free-text option is added automatically; do not add one.",
              items = {
                type = "object",
                properties = {
                  label       = { type = "string", description = "Display text (1-5 words)." },
                  description = { type = "string" },
                },
                required = { "label", "description" },
              },
            },
            multiSelect = {
              type = "boolean",
              description = "Allow multiple selections.",
            },
          },
          required = { "question", "header", "options", "multiSelect" },
        },
      },
    },
    required = { "questions" },
  },
  execute = function(args)
    local questions = args.questions or {}
    if #questions == 0 then
      return "no questions asked"
    end
    local answer = smelt.question.ask("ask_user_question", { questions = questions })
    if not answer then
      smelt.engine.cancel()
      return { content = "user cancelled", is_error = true }
    end

    local parts, native = {}, {}
    for i, q in ipairs(questions) do
      local given = answer[i] or {}
      parts[i] = string.format("q: %s\na: %s", q.question or "", answers.text(given.selected, given.other))
      native[i] = answers.plain(given.selected, given.other)
    end
    return { content = table.concat(parts, "\n\n"), metadata = { answers = native } }
  end,
})
