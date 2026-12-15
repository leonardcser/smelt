-- Built-in ask_user_question tool. Sequential; blocks the LLM turn until the
-- user replies. Each question shows a markdown body, a numbered option menu,
-- and a free-text input below it for custom answers. Multi-select options
-- toggle on Enter, and a trailing Done row submits them.
--
-- With several questions, a tab strip shows progress and Left/Right moves
-- between questions. Answers and drafts persist while navigating, and a final
-- Submit step lists every answer so any of them can be reopened.

local function title_of(q)
  if q.header == nil or q.header == "" then return "question" end
  return q.header
end

local function tab_strip(questions, state, current)
  local spans = { { text = "← ", style = { dim = true } } }
  local function tab(text, active, done)
    if done then spans[#spans + 1] = { text = "✓ ", style = "SmeltSuccess" } end
    local style = active and "SmeltAccent" or (done and {} or { dim = true })
    spans[#spans + 1] = { text = text, style = style }
    spans[#spans + 1] = { text = "  " }
  end
  for i, q in ipairs(questions) do
    tab(title_of(q), i == current, state[i].answer ~= nil)
  end
  tab("Submit", current > #questions, false)
  spans[#spans] = { text = " →", style = { dim = true } }
  return smelt.ui.text({ lines = { spans } })
end

local TARGET = smelt.ui.declare("ask_user_question")
local function open(spec, strip)
  local panels = spec.panels
  if strip then table.insert(panels, 1, { strip, height = "fit" }) end
  return smelt.dialog.new({
    name         = TARGET,
    title        = spec.title,
    blocks_agent = true,
    max_height   = "fill",
    min_height   = 0,
    focus        = spec.focus,
    panels       = panels,
  }):wait()
end

local function selected_labels(q, st)
  local labels = {}
  for n, opt in ipairs(q.options or {}) do
    if st.selected[n] then table.insert(labels, opt.label or "") end
  end
  return labels
end

-- Ask question `i`. Resolves with `{ nav = ±1 }`, `{ index }`, `{ labels }`,
-- `{ custom }`, or nil when dismissed. The custom input draft is saved into
-- the question state whatever the outcome.
local function ask(questions, state, i, paged)
  local q, st = questions[i], state[i]
  local options = q.options or {}
  local multiple = q.multiSelect == true

  local function menu_items()
    local items = {}
    for n, opt in ipairs(options) do
      local label = opt.label or ""
      if multiple then
        label = (st.selected[n] and "[x] " or "[ ] ") .. label
      elseif st.index == n then
        label = label .. " ✓"
      end
      items[n] = { label = label, description = opt.description or "" }
    end
    if multiple then
      local count = #selected_labels(q, st)
      items[#items + 1] = {
        label = "Done",
        description = count == 0 and "select at least one" or string.format("submit %d selected", count),
        disabled = count == 0,
      }
    end
    return items
  end

  local question = smelt.ui.text({ markdown = q.question or "" })
  -- Free-text input for a custom answer, shown below the options.
  local other = smelt.input.new({
    text = st.draft,
    placeholder = "press tab to add your own answer…",
    pad_left = 1, pad_right = 1, scrollbar = false, wrap = true,
  })
  local other_win = other:win()

  local function finish(dialog, value)
    st.draft = other:text()
    dialog:resolve(value)
  end

  -- Multi-select: Enter or a digit toggles an option; the trailing Done row
  -- submits the checked options.
  local menu
  menu = smelt.dialog.menu(menu_items(), {
    selected = st.index or 1,
    on_submit = function(dialog, choice)
      if not multiple then
        finish(dialog, { index = choice.index })
      elseif choice.index > #options then
        finish(dialog, { labels = selected_labels(q, st) })
      else
        st.selected[choice.index] = not st.selected[choice.index]
        menu:set_items(menu_items())
      end
    end,
  })
  local menu_win = menu:win()
  if paged then
    menu_win:key("left", function() finish(smelt.dialog.current(), { nav = -1 }) end)
    menu_win:key("right", function() finish(smelt.dialog.current(), { nav = 1 }) end)
  end

  -- Tab from the menu jumps into the custom input; Esc inside the
  -- input pops focus back to the menu (instead of dismissing). Enter
  -- in the input commits the custom answer when non-empty.
  menu_win:key("tab", function() other_win:focus() end)
  other_win:key("enter", function()
    local custom = other:text()
    if custom == "" then return end
    finish(smelt.dialog.current(), { custom = custom })
  end)
  other_win:key("esc", function() menu_win:focus() end)

  return open({
    title  = paged and "questions" or title_of(q),
    focus  = menu_win,
    panels = {
      { question,  height = "fit" },
      { menu_win,  height = "fit" },
      { other_win, height = "fit" },
    },
  }, paged and tab_strip(questions, state, i))
end

-- Store the answer from `result` on question `i`.
local function record(questions, state, i, result)
  local q, st = questions[i], state[i]
  local options = q.options or {}
  if result.custom then
    local labels = q.multiSelect == true and selected_labels(q, st) or {}
    table.insert(labels, result.custom)
    st.index = nil
    st.native = table.concat(labels, ", ")
    st.answer = "other: " .. st.native
  elseif result.labels then
    st.answer = table.concat(result.labels, ", ")
    st.native = nil
  else
    local picked = options[result.index]
    st.index = result.index
    st.answer = (picked and picked.label) or "(unknown)"
    st.native = nil
  end
end

-- The Submit step. Resolves with `{ nav = -1 }`, `{ go = i }`,
-- `{ submit = true }`, or nil when dismissed.
local function review(questions, state)
  local items, complete = {}, true
  for i, q in ipairs(questions) do
    local answer = state[i].answer
    complete = complete and answer ~= nil
    items[i] = { label = title_of(q), description = answer or "not answered" }
  end
  items[#items + 1] = {
    label = "Submit answers",
    description = complete and "send these answers" or "answer every question first",
    disabled = not complete,
  }
  local menu = smelt.dialog.menu(items, {
    selected = #items,
    on_submit = function(dialog, choice)
      if choice.index <= #questions then
        dialog:resolve({ go = choice.index })
      else
        dialog:resolve({ submit = true })
      end
    end,
  })
  local menu_win = menu:win()
  menu_win:key("left", function() smelt.dialog.current():resolve({ nav = -1 }) end)

  return open({
    title  = "questions",
    focus  = menu_win,
    panels = { { menu_win, height = "fit" } },
  }, tab_strip(questions, state, #questions + 1))
end

-- After answering question `i`, the next unanswered question, or the Submit
-- step once all are answered.
local function next_step(state, i)
  local n = #state
  for step = 1, n do
    local j = (i + step - 1) % n + 1
    if state[j].answer == nil then return j end
  end
  return n + 1
end

smelt.tools.register({
  name = "ask_user_question",
  description = "Ask the user for preferences, instruction clarification, or implementation decisions.",
  execution_mode = "sequential",
  headless = false,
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
            question = {
              type = "string",
              description = "Full question text.",
            },
            header = {
              type = "string",
              description = "Short label (max 12 characters).",
            },
            options = {
              type = "array",
              minItems = 2,
              maxItems = 4,
              description = "An 'Other' free-text option is added automatically; do not add one.",
              items = {
                type = "object",
                properties = {
                  label       = { type = "string", description = "Display text (1-5 words)." },
                  description = { type = "string", description = "Option explanation." },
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

    local state = {}
    for i = 1, #questions do state[i] = { selected = {} } end
    local paged = #questions > 1
    local current = 1

    while true do
      local result
      if current > #questions then
        result = review(questions, state)
      else
        result = ask(questions, state, current, paged)
      end
      if result == nil or (result.index and result.index > #(questions[current].options or {})) then
        smelt.engine.cancel()
        return { content = "user cancelled", is_error = true }
      end

      if result.submit then break end
      if result.nav then
        current = math.max(1, math.min(#questions + 1, current + result.nav))
      elseif result.go then
        current = result.go
      else
        record(questions, state, current, result)
        if not paged then break end
        current = next_step(state, current)
      end
    end

    local parts, answers = {}, {}
    for i, q in ipairs(questions) do
      local st = state[i]
      answers[i] = st.native or st.answer
      parts[i] = string.format("q: %s\na: %s", q.question or "", st.answer)
    end
    return { content = table.concat(parts, "\n\n"), metadata = { answers = answers } }
  end,
})
