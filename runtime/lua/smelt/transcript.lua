-- Root transcript renderer helpers. Rust owns only the single renderer handle;
-- middleware composition is ordinary Lua around that handle.

smelt.transcript = smelt.transcript or {}

--- Bounded tool output metadata passed to transcript renderers.
---@class smelt.transcript.ToolOutput
---@field content_id integer Stable shared-content id accepted by `smelt.layout.content`.
---@field content_revision integer Monotonic content revision.
---@field content_bytes integer Current output size in bytes.
---@field content_lines integer Current logical line count.
---@field content_preview string Bounded text preview for labels and fallback UI, not complete output.
---@field is_error boolean True when the tool result is an error.
---@field metadata? table Bounded tool-specific structured metadata.
---@field content_fields? table<string, smelt.transcript.ContentMetadata> Named retained payloads referenced by opaque content IDs.

--- Metadata for a retained payload whose complete content remains in Rust and is
--- available to renderers only through retained layout leaves.
---@class smelt.transcript.ContentMetadata
---@field content_id integer Stable shared-content id accepted by retained layout leaves.
---@field content_revision integer Monotonic content revision.
---@field content_bytes integer Current content size in bytes.
---@field content_lines integer Current logical line count.
---@field content_preview string Strictly bounded preview for labels, never the complete retained payload.

--- Opaque top-level string argument passed to transcript renderers. Complete field
--- content remains in Rust and is available only through `smelt.layout.content`.
---@class smelt.transcript.ArgumentField
---@field name string Top-level argument name.
---@field content_id integer Stable shared-content id accepted by `smelt.layout.content`.
---@field content_revision integer Monotonic content revision.
---@field content_bytes integer Current field size in bytes.
---@field content_lines integer Current logical line count.
---@field content_preview string Bounded text preview for labels and fallback UI, not complete content.
---@field complete boolean True when the JSON parser has consumed the complete field value.

--- Renderer context.
---@class smelt.transcript.Context
---@field group? smelt.transcript.Block Parent group for a compact `tool_preview`. Its `ctx.width` excludes the list gutter.
---@field view_state "collapsed"|"peek"|"expanded" Effective view state for the node currently being rendered.
---@field part? "tool_header" Requested part when a group renders only part of a child. Otherwise nil.
---@field renderer_generation integer Current renderer generation used for cache invalidation.
---@field surface string Rendering surface name, currently `"transcript"`.
---@field limits table Numeric product row budgets such as `tool_output_rows`.
---@field now_ms integer Unix epoch milliseconds shared by the complete top-level render pass.
---@field width integer Display columns the top-level node renders into. Reading it makes the node render again whenever the width changes; nodes that never read it are only re-wrapped.
---@field render fun(node: smelt.transcript.Block, overrides?: { view_state?: string }): smelt.layout.Node Re-enter the composed root renderer for a semantic child.

--- Bounded semantic metadata for one retained group child. Growing content and
--- complete child payloads are never embedded in group renderer input.
---@class smelt.transcript.GroupChild
---@field id integer Stable child block id.
---@field kind string Semantic block kind.
---@field name? string Tool name.
---@field status? "pending"|"confirm"|"ok"|"err"|"denied" Tool status.
---@field background_state? "running"|"completed"|"failed"|"stopped" Current state of work running separately from the call.
---@field summary_text? string Bounded plain-text summary, without title-suffix metadata such as a timeout.
---@field summary_lines? integer Line count of the complete summary, without trailing blank lines. `summary_text` may hold fewer.
---@field called_at_ms? integer Invocation start as Unix epoch milliseconds.
---@field args? table Bounded argument previews used by collapsed labels.
---@field output? { content_lines?: integer, is_error?: boolean } Bounded output metadata.
---@field event? string Delivery event type. A delivery child also has the delivery fields of `smelt.transcript.Block`, such as `run`, `failed`, `source`, and `process_id`.

--- Bounded semantic transcript metadata passed to the root renderer.
---@class smelt.transcript.Block
---@field id integer Stable block id within the session.
---@field index integer Zero-based block index in transcript order.
---@field pending? boolean True for a note that waits to join history at the next request boundary, or a group of them. Pending blocks end the transcript and render dimmed; one joins as a new block.
---@field kind "user"|"assistant"|"thinking"|"tool"|"group"|"code"|"exec"|"mode"|"delivery"|"compacted"|"compaction_preview" Block kind.
---@field text? string User, mode, or delivery text.
---@field user_lines? table User text as styled span lines, including slash/ref/image accents.
---@field sent_at_ms? integer User-message submission time as Unix epoch milliseconds; absent for undated history.
---@field content? string Code content.
---@field content_id? integer Stable shared-content id for assistant and thinking blocks.
---@field content_revision? integer Monotonic shared-content revision.
---@field content_bytes? integer Shared content size in bytes.
---@field content_lines? integer Shared content logical line count.
---@field content_preview? string Bounded preview for labels and fallback UI, not complete content.
---@field title? string Latest structured reasoning-summary title, or the title of the background agent a delivery reports.
---@field summary_titles? string[] Ordered structured reasoning-summary title history.
---@field reasoning_kind? "summary"|"raw" Reasoning source for thinking blocks.
---@field image_labels? string[] User image labels.
---@field icon? string Mode icon.
---@field hl_group? string Mode highlight group.
---@field lang? string Code language.
---@field call_id? string Tool call id.
---@field name? string Tool name.
---@field args? table Bounded tool-argument previews and complete non-string structured values.
---@field argument_fields? smelt.transcript.ArgumentField[] Opaque top-level string arguments. Complete field content is never included in renderer metadata.
---@field summary? any Tool styled summary lines or compacted summary text. Header parts receive the resolved presentation title here; other parts keep the original summary.
---@field summary_text? string Tool summary as plain text, without title-suffix metadata such as a timeout.
---@field kept? smelt.transcript.Block[] Compacted marker: user, assistant, and tool entries the model still receives verbatim, oldest first.
---@field status? "drafting"|"pending"|"confirm"|"ok"|"err"|"denied"|"completed"|"blocked"|"failed"|"cancelled" Tool status, `"drafting"` while the model still streams the call; or how the background agent a delivery reports ended.
---@field draft? boolean True while the model still streams the tool call.
---@field draft_finished? boolean Draft whose arguments finished streaming.
---@field native? boolean Draft the provider runs itself, outside smelt's tool preflight.
---@field called_at_ms? integer Invocation start as Unix epoch milliseconds.
---@field elapsed_ms? integer Best-known execution duration in milliseconds.
---@field elapsed_active? boolean True only while elapsed time can continue advancing.
---@field background_state? "running"|"completed"|"failed"|"stopped" Where the work a finished call left running in the background stands. `"stopped"` when it was killed or its session ended. `elapsed_ms` then measures from the call's start to the work's end, when that is known.
---@field thinking_summary? string Folded thinking summary text.
---@field user_message? string For a denied call, the user's reason without a label. Otherwise a tool status message.
---@field preview_output? smelt.transcript.ToolOutput Immutable pending output metadata for a promoted finished draft.
---@field background? boolean True when the call's work continues in the background: its result has `metadata.background = true`, or the user moved the running call there. Such a call shows status `"ok"` before its result arrives.
---@field output? smelt.transcript.ToolOutput Tool output metadata.
---@field topic? string Plugin-defined delivery type for `event = "custom"`.
---@field label? string Display label of a custom delivery.
---@field event? "notice"|"custom"|"process_ended"|"monitor_event"|"agent_message"|"agent_ended"|"agent_waiting" What a delivery reports.
---@field run? "process"|"monitor"|"agent"|"custom" What a delivery is about. Deliveries of one run that arrive together join side by side and group.
---@field failed? boolean Whether a delivery reports a failure.
---@field source? string Where a delivery comes from: the process, monitor, sender, or agent.
---@field source_before? string Delivery text before `source`; `text` is `source_before .. source .. source_after`.
---@field source_after? string Delivery text after `source`.
---@field job_id? string Background job a delivery is about: a process, a monitor, or an agent.
---@field process_id? string Process or monitor of a delivery.
---@field exit_code? integer Background process exit code when known.
---@field termination? "exited"|"signaled"|"oom"|"stopped"|"failed" How a background process ended.
---@field ended_at_ms? integer When the process or agent a delivery reports ended, as Unix epoch milliseconds.
---@field name? string Monitor that reported a delivery.
---@field from? string Sender of an agent message.
---@field agent_id? string Background agent that ended or waits.
---@field output_id? integer Stable shared-content id for exec output or a delivery body.
---@field output_revision? integer Shared output revision.
---@field output_bytes? integer Shared output size in bytes.
---@field output_lines? integer Shared output logical line count.
---@field output_preview? string Bounded output preview, not complete content.
---@field command? string Exec command.
---@field command_spans? table Exec command as one styled span line, including the `!` accent.
---@field group_kind? string Registered semantic group name.
---@field bucket? string Stable planner bucket for a group.
---@field view_state? "collapsed"|"peek"|"expanded" Effective group or child view state.
---@field children? smelt.transcript.GroupChild[] Ordered bounded child presentation metadata for a group.
---@field child_ids? integer[] Ordered stable block ids for a group.
---@field child_count? integer Number of semantic children in a group.
---@field tools? smelt.transcript.GroupChild[] Ordered tool children in group parts, excluding non-tool blocks. `status`, `background_state` and `called_at_ms` summarize these calls.
---@field errors? integer Failed calls in group parts, excluding denied calls.
---@field denied? integer Denied calls in group parts.

--- Group selector declared through `smelt.transcript.groups.register`.
---@class smelt.transcript.GroupSelector
---@field kind? string Match block kind.
---@field name? string Match one tool name for tool blocks.
---@field names? string[] Match any listed tool name for tool blocks. Cannot be combined with `name`.
---@field terminal? boolean Match terminal/non-terminal blocks.
---@field fields? table<string,string|integer> Exact block-field matches, such as a delivery's `{ event = "process_ended" }` or `{ run = "agent" }`.

--- Declarative transcript group registration. The host owns planning; the root
--- transcript renderer owns presentation for the resulting semantic group node.
---@class smelt.transcript.GroupSpec
---@field name string Unique group name. Registering the same name replaces it.
---@field priority? integer Higher priority plans first. Defaults to 0.
---@field min? integer Minimum adjacent matching blocks required. Defaults to 2.
---@field default_view? "collapsed"|"peek"|"expanded"|false Initial presentation when the group first appears. `false` keeps the group off until `smelt.settings.transcript.view.groups` gives it a view.
---@field selector smelt.transcript.GroupSelector Declarative block matcher.
---@field bucket? string|string[] Stable field names used to split adjacent matching runs.
---@field through? smelt.transcript.GroupSelector[] Blocks a run continues through, such as `{ { kind = "thinking" } }`. They join the group only between two matching blocks and do not count toward `min`.

--- Options passed to focused tool body and draft callbacks.
---@class smelt.transcript.ToolBodyOptions
---@field gutter? string Prefix rendered before each body line.
---@field width? integer Display columns left for the body after the gutter. Reading it has the same cost as reading `ctx.width`.

--- Public presentation policy for one tool name. A complete `render` callback
--- takes precedence; otherwise the default renderer composes the focused pieces.
--- Registrations are copied and immutable.
---@class smelt.transcript.ToolPresentation
---@field background_hl? string Highlight group of the status marker while the work a call left in the background runs. Default `SmeltProcess`.
---@field denied? string What a denied call left undone, such as `"not written"`, for a tool whose body shows the proposed change. The block reads `denied, not written` above it.
---@field default_view? "collapsed"|"peek"|"expanded" View state a call starts in with the `default` transcript preset. Defaults to expanded, or for a built-in tool to its usual view. The `full` preset expands `"peek"`, and `condensed` collapses every call.
---@field output_rows? integer Positive row limit for this tool's output preview. Overrides `ctx.limits.tool_output_rows` for the body renderer.
---@field render? fun(tool: smelt.transcript.Block, ctx: smelt.transcript.Context, presentation: smelt.transcript.ToolPresentation): smelt.layout.Node Complete replacement renderer.
---@field summary? fun(args: table<string, any>, ctx: { final: boolean }): string|smelt.Span[][]|nil What a call does, from its arguments, for a tool that has no `summary` of its own. The header, the permission dialog and group labels all show it. `ctx.final` is false while the arguments still stream.
---@field title? fun(tool: smelt.transcript.Block, ctx: smelt.transcript.Context): string|smelt.Span[][]|nil Semantic title after the status marker, for headers that also read the call's result. Return nil to use the tool summary.
---@field fold_summary? boolean Show the first line and a hidden line count until expanded, including in group previews.
---@field preview_syntax? string Syntax language for the plain-text summary in a folded group.
---@field description? fun(tool: smelt.transcript.Block|smelt.transcript.GroupChild): string? What the call is for, shown on a line above its header. In a folded group it is above the call's row, or at its right when the group is wide.
---@field body? fun(tool: smelt.transcript.Block, ctx: smelt.transcript.Context, opts?: smelt.transcript.ToolBodyOptions): smelt.layout.Node|nil Expanded body renderer. Return nil to suppress the body.
---@field draft? fun(draft: smelt.transcript.Block, ctx: smelt.transcript.Context, opts?: smelt.transcript.ToolBodyOptions): smelt.layout.Node|nil Draft body renderer. Return nil to suppress the body.
---@field draft_error? fun(draft: smelt.transcript.Block): string|nil Reason smelt's tool preflight will reject the streamed call. When it returns a string the draft shows that error instead of the `draft` body. Not consulted for `native` drafts.
---@field compact? fun(tool: smelt.transcript.Block, ctx: smelt.transcript.Context): string|smelt.layout.Node|nil Collapsed detail renderer. Return nil to suppress the detail.

local internal_transcript = __smelt_internal.transcript
local parts = {}
local part_order = {
  "root", "group", "group_header", "group_preview", "tool_preview",
  "tool", "tool_header", "tool_header_content", "user", "user_content", "assistant",
  "thinking", "exec", "mode", "delivery", "compacted", "compaction_preview", "code",
  "unknown",
}
local tool_presentations = {}
local next_token = 0
local tool_presentation_callbacks = { "render", "summary", "title", "description", "body", "draft", "draft_error", "compact" }

local function copy_tool_presentation(presentation)
  local copy = {}
  copy.background_hl = presentation.background_hl
  copy.denied = presentation.denied
  copy.default_view = presentation.default_view
  copy.output_rows = presentation.output_rows
  copy.fold_summary = presentation.fold_summary
  copy.preview_syntax = presentation.preview_syntax
  for _, field in ipairs(tool_presentation_callbacks) do
    copy[field] = presentation[field]
  end
  return copy
end

local function require_function(name, value)
  if type(value) ~= "function" then
    error("smelt.transcript." .. name .. ": expected function", 3)
  end
end

local function check_opts(name, opts)
  if opts ~= nil and type(opts) ~= "table" then
    error("smelt.transcript." .. name .. ": opts must be a table", 3)
  end
end

local function renderer_part(api, name)
  if name == nil then name = "root" end
  if type(name) ~= "string" or not parts[name] then
    error("smelt.transcript." .. api .. ": unknown renderer part `" .. tostring(name) .. "`", 3)
  end
  return parts[name]
end

local defaults = require("smelt.transcript.defaults")

local function rebuild_renderer()
  for _, name in ipairs(part_order) do
    local part = parts[name]
    local renderer = part.base
    for _, extension_name in ipairs(part.order) do
      local next_renderer = renderer
      local fn = part.extensions[extension_name].fn
      renderer = function(block, ctx)
        return fn(next_renderer, block, ctx)
      end
    end
    part.renderer = renderer
  end
  local root = parts.root.renderer
  internal_transcript.__set_renderer(function(block, ctx)
    if block.kind == "group" then defaults.prepare_group(block) end
    return root(block, ctx)
  end)
end

--- Semantic stages in the bundled transcript composition pipeline.
---@alias smelt.transcript.RendererPart "root"|"group"|"group_header"|"group_preview"|"tool_preview"|"tool"|"tool_header"|"tool_header_content"|"user"|"user_content"|"assistant"|"thinking"|"exec"|"mode"|"delivery"|"compacted"|"compaction_preview"|"code"|"unknown"

--- Options shared by renderer replacements and middleware.
---@class smelt.transcript.RendererOptions
---@field part? smelt.transcript.RendererPart Named renderer part; defaults to `root`.

--- Replace a part's base renderer, keeping its middleware. The default part is
--- `root`, the whole block renderer. Return `smelt.layout.empty()` to hide content.
---@type fun(renderer: fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node, opts?: smelt.transcript.RendererOptions): nil
function smelt.transcript.set_renderer(renderer, opts)
  require_function("set_renderer", renderer)
  check_opts("set_renderer", opts)
  local part = renderer_part("set_renderer", opts and opts.part)
  part.base = renderer
  rebuild_renderer()
end

--- Render a part using its current composition, including later replacements and
--- middleware. To wrap the same part, use `extend_renderer` and delegate with
--- `next` instead of recursively calling this function.
---@type fun(part: smelt.transcript.RendererPart, block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function smelt.transcript.render_part(part, block, ctx)
  return renderer_part("render_part", part).renderer(block, ctx)
end

--- Add or replace named middleware around a renderer part (default `root`).
--- Later extensions run first and delegate with `next(block, ctx)`. Names are
--- scoped to the part. The returned `Reg` removes only this registration instance.
---@type fun(name: string, renderer: fun(next: fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node, block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node, opts?: smelt.transcript.RendererOptions): smelt.Reg
function smelt.transcript.extend_renderer(name, renderer, opts)
  if type(name) ~= "string" or name == "" then
    error("smelt.transcript.extend_renderer: name must be a non-empty string", 2)
  end
  require_function("extend_renderer", renderer)

  check_opts("extend_renderer", opts)
  local part = renderer_part("extend_renderer", opts and opts.part)
  next_token = next_token + 1
  local token = next_token
  if not part.extensions[name] then part.order[#part.order + 1] = name end
  part.extensions[name] = { fn = renderer, token = token }
  rebuild_renderer()

  return smelt.reg.new(function()
    local entry = part.extensions[name]
    if not entry or entry.token ~= token then return end
    part.extensions[name] = nil
    for i = #part.order, 1, -1 do
      if part.order[i] == name then
        table.remove(part.order, i)
        break
      end
    end
    rebuild_renderer()
  end)
end

--- Bump the renderer generation after changing closed-over state that affects
--- renderer output without calling `set_renderer`, `extend_renderer`, or a
--- registration's `:remove()`.
---@type fun(): integer
function smelt.transcript.invalidate_renderer()
  return internal_transcript.__invalidate_renderer()
end

--- Register or replace presentation policy for a tool. The supported fields are
--- copied, so later table mutation has no effect; re-register to change behavior.
--- The returned registration removes only this exact replacement.
--- Registering presentation changes rebuilds the composed root renderer so all
--- cached standalone and grouped nodes invalidate.
---@type fun(name: string, presentation: smelt.transcript.ToolPresentation): smelt.Reg
function smelt.transcript.register_tool(name, presentation)
  if type(name) ~= "string" or name == "" then
    error("smelt.transcript.register_tool: name must be a non-empty string", 2)
  end
  if type(presentation) ~= "table" then
    error("smelt.transcript.register_tool: presentation must be a table", 2)
  end
  for _, field in ipairs(tool_presentation_callbacks) do
    if presentation[field] ~= nil and type(presentation[field]) ~= "function" then
      error("smelt.transcript.register_tool: presentation." .. field .. " must be a function", 2)
    end
  end
  for _, field in ipairs({ "background_hl", "denied", "preview_syntax" }) do
    if presentation[field] ~= nil and type(presentation[field]) ~= "string" then
      error("smelt.transcript.register_tool: presentation." .. field .. " must be a string", 2)
    end
  end

  if presentation.fold_summary ~= nil and type(presentation.fold_summary) ~= "boolean" then
    error("smelt.transcript.register_tool: presentation.fold_summary must be a boolean", 2)
  end
  local rows = presentation.output_rows
  if rows ~= nil and (type(rows) ~= "number" or rows < 1 or not math.tointeger(rows)) then
    error("smelt.transcript.register_tool: presentation.output_rows must be a positive integer", 2)
  end

  local retained = copy_tool_presentation(presentation)
  internal_transcript.__set_tool_view(name, retained.default_view)
  next_token = next_token + 1
  local token = next_token
  tool_presentations[name] = { presentation = retained, token = token }
  rebuild_renderer()

  return smelt.reg.new(function()
    local entry = tool_presentations[name]
    if not entry or entry.token ~= token then return end
    tool_presentations[name] = nil
    internal_transcript.__set_tool_view(name, nil)
    rebuild_renderer()
  end)
end

--- Return a copy of the current presentation policy for `name`, or nil. Mutating
--- the returned table has no effect; re-register the tool to change its presentation.
--- An agent's tool `provider/tool` without one of its own takes the one
--- registered for its kind of agent, as `claude-code/tool` or `acp/tool`.
---@type fun(name: string): smelt.transcript.ToolPresentation?
function smelt.transcript.get_tool_presentation(name)
  local entry = tool_presentations[name]
  if not entry then
    local provider, tool = name:match("^([^/]+)/(.+)$")
    local agent = provider and smelt.provider and smelt.provider.agent(provider)
    entry = agent and tool_presentations[agent .. "/" .. tool]
  end
  return entry and copy_tool_presentation(entry.presentation) or nil
end

smelt.transcript.groups = smelt.transcript.groups or {}

local function require_table(name, value)
  if type(value) ~= "table" then
    error("smelt.transcript." .. name .. ": expected table", 3)
  end
end

--- Register or replace a declarative transcript group type. This only declares
--- planning metadata; Rust owns deterministic adjacent-run planning and the
--- composed root transcript renderer presents resulting group nodes.
---@type fun(spec: smelt.transcript.GroupSpec): smelt.Reg
function smelt.transcript.groups.register(spec)
  require_table("groups.register", spec)
  if type(spec.name) ~= "string" or spec.name == "" then
    error("smelt.transcript.groups.register: spec.name must be a non-empty string", 2)
  end
  if type(spec.selector) ~= "table" then
    error("smelt.transcript.groups.register: spec.selector must be a table", 2)
  end

  local token = internal_transcript.__register_group(spec)
  local name = spec.name
  return smelt.reg.new(function()
    internal_transcript.__unregister_group(name, token)
  end)
end

--- The renderer context with the current header's block and timing. Reading
--- `width` opts into re-rendering on resize, as in other transcript renderers.
---@class smelt.transcript.HeaderContext
---@field view_state "collapsed"|"peek"|"expanded" Effective view state.
---@field width integer Available display columns.
---@field now_ms integer Render time as Unix epoch milliseconds.
---@field group? smelt.transcript.Block Parent group of a preview child.
---@field block smelt.transcript.Block|smelt.transcript.GroupChild The tool, group header or visible preview child.
---@field preview boolean True for a one-row child of a folded group.
---@field elapsed_ms? integer Elapsed time, including work still running in the background.
---@field hidden_lines integer Folded summary lines.
---@field refresh_after fun(ms: integer) Request another render; the earliest request wins.

---@class smelt.transcript.Header
---@field add fun(self: smelt.transcript.Header, name: string, source: fun(ctx: smelt.transcript.HeaderContext): (string|smelt.Span|smelt.Span[]|nil), opts?: { section?: "above"|"marker"|"prefix"|"tail"|"annotation"|"right", tool?: string, order?: number }): smelt.Reg Add or replace a source. Built-ins keep their section by default. Removing the registration restores the previous source.
---@field remove fun(self: smelt.transcript.Header, name: string, opts?: { tool?: string }) Hide a source everywhere or for one tool.
---@field clear fun(self: smelt.transcript.Header) Remove all sources, leaving the summary.
---@field builtin fun(self: smelt.transcript.Header, name: string): (fun(ctx: smelt.transcript.HeaderContext): (string|smelt.Span|smelt.Span[]|nil))? Original source, even after removal.

--- Named sources around the tool summary, also used in folded group previews.
---@type smelt.transcript.Header
smelt.transcript.header = require("smelt.transcript.header").sources

local builtins = require("smelt.transcript.builtins")
for _, name in ipairs(part_order) do
  local key = "render_" .. name
  parts[name] = {
    base = name == "root" and defaults.render or defaults[key] or builtins[key],
    extensions = {},
    order = {},
  }
end
rebuild_renderer()

builtins.register()
require("smelt.transcript.native").register()

package.loaded["smelt.transcript"] = smelt.transcript

return smelt.transcript
