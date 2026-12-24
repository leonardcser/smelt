-- Built-in ask_user_question tool. Sequential; blocks the LLM turn until the
-- user replies. Each question shows its text, a numbered option list, and a
-- free-text input below it for custom answers. Multi-select options toggle
-- on Enter, and a trailing Done row submits them.
--
-- With several questions, a tab row shows progress and Left/Right moves
-- between questions. Answers and drafts persist while navigating, and a final
-- Submit step lists every answer so any of them can be reopened.

-- The question UI loads with the first call: headless hosts register this
-- tool too, and have no UI to load it against.
local frame, glyphs, choice_kit
local function load_ui()
  frame = frame or require("smelt.chrome.frame")
  glyphs = glyphs or require("smelt.chrome.glyphs")
  choice_kit = choice_kit or require("smelt.widgets.choices")
end

local function title_of(q)
  if q.header == nil or q.header == "" then return "question" end
  return q.header
end

-- One row of page names: answered pages carry a check, the open page is
-- marked as selected.
local function tab_row(questions, state, current)
  local spans = {}
  local function tab(text, active, done)
    if #spans > 0 then spans[#spans + 1] = { text = "   " } end
    if done then spans[#spans + 1] = { text = glyphs.ok .. " ", style = { fg = "SmeltSuccess" } } end
    local look = active and { fg = "SmeltAccent", bold = true } or (done and { fg = false } or choice_kit.MUTED)
    spans[#spans + 1] = { text = text, style = look }
  end
  for i, q in ipairs(questions) do
    tab(title_of(q), i == current, state[i].answer ~= nil)
  end
  tab("submit", current > #questions, false)
  return choice_kit.text({ spans }, { wrap = true })
end

-- The question, first and prominent. Plain questions are bold; questions
-- with markdown render as markdown.
local function question_view(text)
  text = tostring(text or "")
  if text:find("[`*_#%[]") then return smelt.ui.text({ markdown = text }) end
  local lines = {}
  for line in (text .. "\n"):gmatch("([^\n]*)\n") do
    lines[#lines + 1] = { { text = line, style = { fg = false, bold = true } } }
  end
  return choice_kit.text(lines)
end

local TARGET = smelt.ui.declare("ask_user_question")

-- Open one page. `rows` are body nodes; with several questions a tab row
-- and a gap go first.
local function open(show, spec, tabs)
  local items = {}
  if tabs then
    items[#items + 1] = { smelt.ui.leaf(tabs), height = "fit" }
    items[#items + 1] = { choice_kit.gap(), height = 1 }
  end
  for _, row in ipairs(spec.rows) do items[#items + 1] = row end
  return show({
    name         = TARGET,
    kind         = "sheet",
    title        = spec.title,
    context      = spec.context,
    hints        = spec.hints,
    max_height   = "fill",
    min_height   = 0,
    focus        = spec.focus,
    layout       = smelt.ui.slot(TARGET, { panels = items }),
  })
end

local function selected_labels(q, st)
  local labels = {}
  for n, opt in ipairs(q.options or {}) do
    if st.selected[n] then table.insert(labels, opt.label or "") end
  end
  return labels
end

local function page_context(questions, i)
  if #questions == 1 then return title_of(questions[1]) end
  return i .. " of " .. #questions
end

-- Ask question `i`. Resolves with `{ nav = ±1 }`, `{ index }`, `{ labels }`,
-- `{ custom }`, or nil when dismissed. The custom input draft is saved into
-- the question state whatever the outcome.
local function ask(show, questions, state, i, paged)
  local q, st = questions[i], state[i]
  local options = q.options or {}
  local multiple = q.multiSelect == true
  local check = { { text = glyphs.ok, style = { fg = "SmeltSuccess" } } }

  local function items()
    local out = {}
    for n, opt in ipairs(options) do
      local label = opt.label or ""
      if multiple then label = (st.selected[n] and "[x] " or "[ ] ") .. label end
      out[n] = {
        label = label,
        description = opt.description,
        mark = (not multiple and st.index == n) and check or nil,
      }
    end
    if multiple then
      local count = #selected_labels(q, st)
      out[#out + 1] = {
        label = "done",
        description = count == 0 and "select at least one" or (count .. " selected"),
        disabled = count == 0,
      }
    end
    return out
  end

  -- Free-text input for a custom answer, shown below the options.
  local other = smelt.input.new({
    text = st.draft,
    placeholder = "your own answer" .. glyphs.ell,
    pad_left = frame.PAD, pad_right = frame.PAD, scrollbar = false, wrap = true,
  })
  local other_win = other:win()

  local function finish(value)
    st.draft = other:text()
    local dialog = smelt.dialog.current()
    if dialog then dialog:resolve(value) end
  end

  -- Multi-select: Enter or a digit toggles an option; the trailing Done row
  -- submits the checked options.
  local question = question_view(q.question)
  local choices
  choices = choice_kit.decision(items(), {
    subject = question,
    selected = st.index or 1,
    on_submit = function(index)
      if not multiple then
        finish({ index = index })
      elseif index > #options then
        finish({ labels = selected_labels(q, st) })
      else
        st.selected[index] = not st.selected[index]
        choices:set_items(items())
      end
    end,
  })
  local menu_win = choices:win()
  if paged then
    menu_win:key("left", function() finish({ nav = -1 }) end)
    menu_win:key("right", function() finish({ nav = 1 }) end)
  end

  -- Tab from the options jumps into the custom input; Esc inside the
  -- input pops focus back to the options (instead of dismissing). Enter
  -- in the input commits the custom answer when non-empty.
  menu_win:key("tab", function() other_win:focus() end)
  other_win:key("enter", function()
    local custom = other:text()
    if custom == "" or not choices:can_submit(other_win) then return end
    finish({ custom = custom })
  end)
  other_win:key("esc", function() menu_win:focus() end)

  return open(show, {
    title   = choices:title(paged and "questions" or "question"),
    context = page_context(questions, i),
    hints   = { { "enter", multiple and "toggle" or "choose" }, { "tab", "own answer" }, { "?", "keys" } },
    focus   = menu_win,
    rows    = {
      { smelt.ui.leaf(question), height = "fit" },
      choice_kit.spaced(choices:node()),
      choice_kit.spaced(smelt.ui.leaf(other_win)),
    },
  }, paged and tab_row(questions, state, i))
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
local function review(show, questions, state)
  local items, complete = {}, true
  for i, q in ipairs(questions) do
    local answer = state[i].answer
    complete = complete and answer ~= nil
    items[i] = { label = title_of(q), description = answer or "not answered" }
  end
  items[#items + 1] = {
    label = "submit answers",
    description = not complete and "answer every question first" or nil,
    disabled = not complete,
  }
  local choices = choice_kit.decision(items, {
    selected = #items,
    on_submit = function(index)
      local dialog = smelt.dialog.current()
      if not dialog then return end
      if index <= #questions then
        dialog:resolve({ go = index })
      else
        dialog:resolve({ submit = true })
      end
    end,
  })
  local menu_win = choices:win()
  menu_win:key("left", function() smelt.dialog.current():resolve({ nav = -1 }) end)

  return open(show, {
    title   = choices:title("questions"),
    context = "review",
    hints   = { { "enter", "choose" }, { "?", "keys" } },
    focus   = menu_win,
    rows    = { { choices:node(), height = "fit" } },
  }, tab_row(questions, state, #questions + 1))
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
    load_ui()
    local state = {}
    for i = 1, #questions do state[i] = { selected = {} } end
    local complete = smelt.ui.request(function(show)
      local paged = #questions > 1
      local current = 1
      while true do
        local result
        if current > #questions then
          result = review(show, questions, state)
        else
          result = ask(show, questions, state, current, paged)
        end
        if not result or (result.index and result.index > #questions[current].options) then return false end
        if result.submit then return true end
        if result.nav then
          current = math.max(1, math.min(#questions + 1, current + result.nav))
        elseif result.go then
          current = result.go
        else
          record(questions, state, current, result)
          if not paged then return true end
          current = next_step(state, current)
        end
      end
    end)
    if not complete then
      smelt.engine.cancel()
      return { content = "user cancelled", is_error = true }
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
