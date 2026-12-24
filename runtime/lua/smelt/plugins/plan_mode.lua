-- The `present_plan` tool and its approval UI. The plan mode itself is in
-- `smelt.modes`, so headless sessions have it too.

local choices = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("plan")

local function read_text(path)
  local text = smelt.fs.read(path)
  return text
end

local function output_plan_path(output)
  local metadata = output and output.metadata
  return type(metadata) == "table" and metadata.plan_path or nil
end

local function plan_result(content, path, artifact_dir, action, plan)
  return {
    content = content,
    metadata = {
      plan_path = path,
      artifact_dir = artifact_dir,
      action = action,
    },
    display_content = {
      plan = plan,
    },
  }
end

local function plan_file_view(args, path)
  args = args or {}
  path = path or args.plan_path or ""
  local content = args.plan
  if content == nil and path ~= "" then content = read_text(path) or "" end
  return smelt.layout.file_view({
    content = content or "",
    path    = path,
    lang    = "markdown",
  })
end

local function retained_plan_file_view(output)
  local content = output and output.content_fields and output.content_fields.plan
  if not (content and content.content_id) then return nil end
  return smelt.layout.content(content.content_id, {
    format = "file",
    path = output_plan_path(output) or "",
    lang = "markdown",
  })
end

smelt.transcript.register_tool("present_plan", {
  body = function(block)
    if block.status == "pending" or block.status == "confirm" or not block.output then return nil end
    return retained_plan_file_view(block.output)
  end,
})

local PLAN_KIND = "smelt.plan"

local function now_stamp()
  return smelt.time.format("%Y%m%d-%H%M%S")
end

local function iso_time()
  return smelt.time.format("%Y-%m-%dT%H:%M:%SZ", { utc = true })
end

local function slugify(value)
  local slug = smelt.text.slugify(tostring(value or ""))
  if slug == "" then return "plan" end
  return slug
end

local function title_for(args, slug)
  local title = smelt.text.trim(args.title or "")
  if title ~= "" then return title end
  return (slug:gsub("-", " "))
end

local function write_text(path, content)
  return smelt.fs.write(path, content)
end

local function parent_dir(path)
  return tostring(path or ""):match("^(.*)/[^/]*$")
end

local function session_plans_dir()
  local artifact_dir = smelt.session.info().artifact_dir
  if artifact_dir == nil or artifact_dir == "" then return nil, "no session artifact directory" end
  return artifact_dir .. "/plans"
end

local function is_child_plan_dir(dir, plans_dir)
  if type(dir) ~= "string" or dir == "" then return false end
  if dir:find("..", 1, true) then return false end
  local prefix = plans_dir .. "/"
  return dir:sub(1, #prefix) == prefix
end

local function create_artifact_dir(plans_dir, slug)
  local ok, err = smelt.fs.mkdir(plans_dir)
  if not ok then return nil, err end

  local base = now_stamp() .. "-" .. slug
  local dir = plans_dir .. "/" .. base
  local n = 2
  while smelt.fs.stat(dir) do
    dir = plans_dir .. "/" .. base .. "-" .. n
    n = n + 1
  end

  ok, err = smelt.fs.mkdir(dir)
  if not ok then return nil, err end
  return dir
end

local function manifest_table(title, slug, status, created_at, updated_at)
  return {
    version = 1,
    kind = PLAN_KIND,
    title = title,
    slug = slug,
    status = status,
    created_at = created_at,
    updated_at = updated_at,
    plan_path = "plan.md",
  }
end

local function read_manifest(path)
  local text, read_err = smelt.fs.read(path)
  if not text then return nil, read_err end
  local manifest, json_err = smelt.json.decode(text)
  if not manifest then return nil, json_err end
  if type(manifest) ~= "table" or manifest.kind ~= PLAN_KIND then return nil, "invalid plan manifest" end
  return manifest
end

local function validate_plan_path(path, plans_dir)
  if type(path) ~= "string" or path == "" then return nil, nil, nil, "missing plan_path" end
  if path:find("..", 1, true) then return nil, nil, nil, "plan_path must not contain '..'" end
  if not path:match("/plan%.md$") then return nil, nil, nil, "plan_path must point to a plan.md file" end

  local artifact_dir = parent_dir(path)
  if not is_child_plan_dir(artifact_dir, plans_dir) then
    return nil, nil, nil, "plan_path must be inside the current session plans directory"
  end
  local info = smelt.fs.stat(path)
  if not info or info.kind ~= "file" then return nil, nil, nil, "plan_path does not exist" end

  local manifest, manifest_err = read_manifest(artifact_dir .. "/manifest.json")
  if not manifest then return nil, nil, nil, "plan manifest is missing or invalid: " .. (manifest_err or "unknown") end
  return artifact_dir, path, manifest
end

local function save_manifest(artifact_dir, title, slug, status, created_at)
  local content = smelt.json.encode(
    manifest_table(title, slug, status, created_at, iso_time()),
    { pretty = true }
  ) .. "\n"
  local ok, err = write_text(artifact_dir .. "/manifest.json", content)
  if not ok then return nil, nil, err end
  return artifact_dir, artifact_dir .. "/plan.md"
end

local function save_new_plan(args, status)
  local plans_dir, dir_err = session_plans_dir()
  if not plans_dir then return nil, nil, dir_err end
  if smelt.text.trim(args.title or "") == "" then return nil, nil, "missing title" end
  if smelt.text.trim(args.slug or "") == "" then return nil, nil, "missing slug" end
  if type(args.plan) ~= "string" or args.plan == "" then return nil, nil, "missing plan" end

  local slug = slugify(args.slug)
  local title = title_for(args, slug)
  local artifact_dir, err = create_artifact_dir(plans_dir, slug)
  if not artifact_dir then return nil, nil, err end

  local plan_path = artifact_dir .. "/plan.md"
  local ok
  ok, err = write_text(plan_path, args.plan)
  if not ok then return nil, nil, err end
  return save_manifest(artifact_dir, title, slug, status, iso_time())
end

local function update_existing_plan_status(plan_path, status)
  local plans_dir, dir_err = session_plans_dir()
  if not plans_dir then return nil, nil, dir_err end

  local artifact_dir, path, manifest, err = validate_plan_path(plan_path, plans_dir)
  if not artifact_dir then return nil, nil, err end
  local title = manifest.title or "plan"
  local slug = manifest.slug or slugify(title)
  local created_at = manifest.created_at or iso_time()
  local saved_dir, saved_path, save_err = save_manifest(artifact_dir, title, slug, status, created_at)
  return saved_dir, saved_path or path, save_err
end

local function save_plan(args, status)
  if type(args.plan_path) == "string" and args.plan_path ~= "" then
    local artifact_dir, path, err = update_existing_plan_status(args.plan_path, status)
    return artifact_dir, path, err
  end
  return save_new_plan(args, status)
end

-- Let the user edit plan `text` full screen, and return it once they leave
-- the editor. Saves go to the plan file at `path` when there is one. Yields.
local function revise_plan(label, text, path)
  local saved, waiting, task = text, true, nil
  local function commit(old, new)
    if path then
      if read_text(path) ~= old then return "the plan changed on disk" end
      local ok, err = write_text(path, new)
      if not ok then return err end
    elseif not waiting then
      return "the plan is no longer under review"
    end
    saved = new
  end
  local file = require("smelt.editor").draft(label, text, commit, function() smelt.task.resume(task, true) end)
  if not file then return text end
  local ok, err = pcall(smelt.task.external, function(id) task = id end, { interactive = true })
  waiting = false
  if not ok then
    file:abandon()
    error(err, 0)
  end
  return saved
end

-- The mode each approval switches to, and what the model does after a decision.
local DECIDED_MODE = { approve = "read", apply = "write" }
local NEXT_STEP = {
  draft = "\nstay in plan mode and continue refining the plan before implementation; use read_file and edit_file with the full plan path above when revising this draft",
  approve = "plan approved\n\nproceed with the implementation in read mode and this saved plan as the reference",
  apply = "plan approved\n\nproceed with the implementation in write mode, using this saved plan as the reference",
}

local function register_present_plan()
  smelt.tools.register({
    name = "present_plan",
    description = "Present a written plan for the user to save as a draft, approve in read mode, or approve in write mode. Call this after discussing the plan with the user.",
    modes = { "plan" },
    access = "read",
    asks = true,
    execution_mode = "sequential",
    parameters = {
      type = "object",
      properties = {
        title = {
          type = "string",
          description = "Short human-readable title for a new plan artifact.",
        },
        slug = {
          type = "string",
          description = "Short kebab-case filename slug for a new plan artifact.",
        },
        plan = {
          type = "string",
          description = "Markdown plan body for a new plan artifact. Omit when presenting an existing plan_path.",
        },
        plan_path = {
          type = "string",
          description = "Full path to an existing saved plan.md to present after refining it with read_file/edit_file.",
        },
      },
    },
    summary = function(args)
      return tostring(args.title or args.slug or args.plan_path or "plan")
    end,
    preview = function(args)
      return plan_file_view(args or {})
    end,
    execute = function(args)
      args = args or {}
      local plan = args.plan or ""
      local plan_path
      if type(args.plan_path) == "string" and args.plan_path ~= "" then
        local plans_dir, dir_err = session_plans_dir()
        if not plans_dir then return { content = dir_err, is_error = true } end
        local _, path, _, path_err = validate_plan_path(args.plan_path, plans_dir)
        if not path then return { content = path_err, is_error = true } end
        plan_path, plan = path, read_text(path) or ""
      elseif plan == "" then
        return { content = "present_plan requires either plan_path or title, slug, and plan", is_error = true }
      elseif smelt.text.trim(args.title or "") == "" then
        return { content = "present_plan requires title for a new plan", is_error = true }
      elseif smelt.text.trim(args.slug or "") == "" then
        return { content = "present_plan requires slug for a new plan", is_error = true }
      end

      local name = smelt.text.trim(args.title or "")
      if name == "" then name = (args.plan_path or ""):match("([^/]+)/plan%.md$") or "" end
      local presented = plan
      local action
      repeat
        action = choices.choose({
          name = TARGET, title = "plan", context = name,
          subject = { markdown = plan },
          items = {
            { label = "save draft",        description = "keep planning",           action = "draft" },
            { label = "approve",           description = "implement in read mode",  action = "approve" },
            { label = "approve and apply", description = "implement in write mode", action = "apply" },
            { label = "edit",              description = "revise before deciding",  action = "edit" },
          },
        })
        if action == "edit" then
          plan = revise_plan(name, plan, plan_path)
          args.plan = plan
        end
      until action ~= "edit"

      -- The model only knows the plan it presented.
      local revision = plan ~= presented and "\n\nthe user edited the plan; it now reads:\n\n" .. plan or ""
      if action == nil then
        return {
          content = "plan dismissed; continue discussing or call present_plan again when ready" .. revision,
          is_error = true,
        }
      end

      local artifact_dir, path, err = save_plan(args, action == "draft" and "draft" or "approved")
      if not path then
        return { content = "failed to save plan: " .. (err or "unknown"), is_error = true }
      end

      local mode = DECIDED_MODE[action]
      if mode then smelt.mode.set(mode) end
      local content = "wrote plan to " .. path .. "\nplan artifact directory: " .. artifact_dir
        .. "\n" .. NEXT_STEP[action] .. revision
      return plan_result(content, path, artifact_dir, action, plan)
    end,
  })
end

register_present_plan()
