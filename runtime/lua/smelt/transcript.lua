-- Root transcript renderer helpers. Rust owns only the single renderer handle;
-- the parts it composes are extension points.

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
---@field index integer Position of the block in the transcript.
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
---@field draft_error? string Why smelt will reject the streamed call, from the `draft_error` of its tool definition. It shows in place of the draft body.
---@field native? boolean Draft the provider runs itself, outside smelt's tool preflight.
---@field called_at_ms? integer Invocation start as Unix epoch milliseconds.
---@field elapsed_ms? integer Best-known execution duration in milliseconds.
---@field elapsed_active? boolean True only while elapsed time can continue advancing.
---@field display_state? any What the tool set with `smelt.tools.set_display_state`, during the call or after it.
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
---@field source? string Where a delivery comes from: the process (its name, or its id without one), monitor, sender, or agent.
---@field source_before? string Delivery text before `source`; `text` is `source_before .. source .. source_after`.
---@field source_after? string Delivery text after `source`.
---@field job_id? string Background job a delivery is about: a process, a monitor, or an agent.
---@field process_id? string Process or monitor of a delivery.
---@field exit_code? integer Background process exit code when known.
---@field termination? "exited"|"signaled"|"oom"|"stopped"|"failed" How a background process ended.
---@field ended_at_ms? integer When the process or agent a delivery reports ended, as Unix epoch milliseconds.
---@field name? string Monitor that reported a delivery, or what the process that ended did.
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
---@field compact? fun(tool: smelt.transcript.Block, ctx: smelt.transcript.Context): string|smelt.layout.Node|nil Collapsed detail renderer. Return nil to suppress the detail.

local internal_transcript = __smelt_internal.transcript
local parts = {}

local function copy_table(value)
  local copy = {}
  for key, field in pairs(value) do copy[key] = field end
  return copy
end

local defaults = require("smelt.transcript.defaults")

local invalidate = internal_transcript.__invalidate_renderer
local shown_presentations = {}
local tool_presentations = require("smelt.ui.registry").new(invalidate, function(entry, old)
  local name = (entry or old).name
  shown_presentations[name] = entry and entry.presentation
  internal_transcript.__set_tool_view(name, entry and entry.presentation.default_view)
end)

--- Semantic stages in the bundled transcript composition pipeline. `root` renders
--- every block; the others render one kind of block or one piece of it. Wrap or
--- replace one with `smelt.extend("transcript.<part>", ...)`. Return
--- `smelt.layout.empty()` to hide content.
---@alias smelt.transcript.RendererPart "root"|"group"|"group_header"|"group_preview"|"tool_preview"|"tool"|"tool_header"|"tool_header_content"|"user"|"user_content"|"assistant"|"thinking"|"exec"|"mode"|"delivery"|"compacted"|"compaction_preview"|"code"|"unknown"

--- Render a part as it is currently composed, extensions included. To wrap the
--- same part, use `smelt.extend` and call `next` instead.
---@type fun(part: smelt.transcript.RendererPart, block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function smelt.transcript.render_part(part, block, ctx)
  local render = parts[part]
  if not render then error("smelt.transcript.render_part: unknown part `" .. tostring(part) .. "`", 2) end
  return render(block, ctx)
end

--- Bump the renderer generation after changing closed-over state that affects
--- renderer output. Registering or removing an extension or presentation does it.
---@type fun(): integer
function smelt.transcript.invalidate_renderer()
  return internal_transcript.__invalidate_renderer()
end

--- Set how calls of a tool look in the transcript. The fields are copied, so
--- later table mutation has no effect; register again to change them. Registering
--- an existing name replaces that presentation until the returned `Reg` is removed.
---@type fun(name: string, presentation: smelt.transcript.ToolPresentation): smelt.Reg
function smelt.transcript.register_tool(name, presentation)
  if type(name) ~= "string" or name == "" then
    error("smelt.transcript.register_tool: name must be a non-empty string", 2)
  end
  presentation = __smelt_internal.options("smelt.transcript.ToolPresentation", presentation)
  if presentation.output_rows then
    assert(presentation.output_rows > 0, "smelt.transcript.ToolPresentation.output_rows: must be positive")
  end
  return tool_presentations:add({ name = name, presentation = copy_table(presentation) })
end

--- Return a copy of the current presentation policy for `name`, or nil. Mutating
--- the returned table has no effect; re-register the tool to change its presentation.
--- An agent's tool `provider/tool` without one of its own takes the one
--- registered for its kind of agent, as `claude-code/tool` or `acp/tool`.
---@type fun(name: string): smelt.transcript.ToolPresentation?
function smelt.transcript.get_tool_presentation(name)
  local presentation = shown_presentations[name]
  if not presentation then
    local provider, tool = name:match("^([^/]+)/(.+)$")
    local agent = provider and smelt.provider.agent(provider)
    presentation = agent and shown_presentations[agent .. "/" .. tool]
  end
  return presentation and copy_table(presentation) or nil
end

smelt.transcript.groups = smelt.transcript.groups or {}

--- Register a transcript group. This only declares how adjacent blocks group;
--- the composed root transcript renderer presents the group nodes. Registering
--- an existing name replaces that group until the returned `Reg` is removed.
---@type fun(spec: smelt.transcript.GroupSpec): smelt.Reg
function smelt.transcript.groups.register(spec)
  return internal_transcript.__register_group(spec)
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

---@class smelt.transcript.HeaderSourceOpts
---@field section? "above"|"marker"|"prefix"|"tail"|"annotation"|"right" Built-ins keep their section by default; others use `annotation`.
---@field tool? string Only for calls of this tool.
---@field order? number Position in the section.

---@class smelt.transcript.HeaderRemoveOpts
---@field tool? string Hide the source only for calls of this tool.

---@class smelt.transcript.Header
---@field add fun(self: smelt.transcript.Header, name: string, source: fun(ctx: smelt.transcript.HeaderContext): (string|smelt.Span|smelt.Span[]|nil), opts?: smelt.transcript.HeaderSourceOpts): smelt.Reg Add or replace a source. Removing the registration restores the previous source.
---@field remove fun(self: smelt.transcript.Header, name: string, opts?: smelt.transcript.HeaderRemoveOpts) Hide a source everywhere or for one tool.
---@field clear fun(self: smelt.transcript.Header) Remove all sources, leaving the summary.
---@field builtin fun(self: smelt.transcript.Header, name: string): (fun(ctx: smelt.transcript.HeaderContext): (string|smelt.Span|smelt.Span[]|nil))? Original source, even after removal.

--- Named sources around the tool summary, also used in folded group previews.
---@type smelt.transcript.Header
smelt.transcript.header = require("smelt.transcript.header").sources

local builtins = require("smelt.transcript.builtins")
for _, name in ipairs(__smelt_internal.literals("smelt.transcript.RendererPart")) do
  local key = "render_" .. name
  local base = name == "root" and defaults.render or defaults[key] or builtins[key]
  parts[name] = __smelt_internal.extension_point("transcript." .. name, base, invalidate)
end
internal_transcript.__set_renderer(function(block, ctx)
  if block.kind == "group" then defaults.prepare_group(block) end
  return parts.root(block, ctx)
end)

builtins.register()
require("smelt.transcript.native").register()

package.loaded["smelt.transcript"] = smelt.transcript

return smelt.transcript
