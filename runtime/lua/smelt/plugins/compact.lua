-- Compacts older history while preserving a live recent suffix.
--
-- Decides when to compact and what to do with the summary, which the engine
-- writes (`smelt.engine.compact`).
if not smelt.frontend.runs_session() then return {} end

local TARGET = smelt.ui.declare("compact")
local recovery_open = false
local pending_recovery

-- Without a UI to ask in, a failed compaction ends the turn with its error.
local function offer_context_recovery()
	if recovery_open or not smelt.frontend.is_interactive() then return end
	recovery_open = true
	local guard = smelt.guard("session")
	smelt.spawn(function()
		local ok, picked = pcall(function()
			return smelt.question.ask("choice", {
				name = TARGET, title = "context full", context = smelt.signal.get("model"),
				subject = {
					lines = { { { text = "this model cannot compact the history", style = { fg = false, bold = true } } } },
				},
				items = {
					{ label = "keep session", description = "nothing changes", action = "keep" },
					{ label = "retry compaction", description = "summarize older turns again", action = "retry" },
					{ label = "archive and continue", description = "save the history, start fresh", action = "archive" },
				},
			})
		end)
		recovery_open = false
		if not ok or not guard:alive() or not picked then return end
		if picked == "retry" then
			smelt.cmd.run("compact")
		elseif picked == "archive" then
			local archived, err = pcall(__smelt_internal.session.__continue_archived, require("smelt.goal").status_text() or "")
			if not archived then
				smelt.notify.error(tostring(err))
			end
		end
	end)
end

local function recover_context()
	-- A dialog spawned by the failing request is turn-scoped and would be
	-- cancelled when the engine aborts. Offer recovery after that turn ends.
	if smelt.engine.state().turn_active then
		pending_recovery = smelt.guard("session")
	else
		offer_context_recovery()
	end
end

smelt.events.on("turn_end", function(event)
	local pending = pending_recovery
	pending_recovery = nil
	if (pending and pending:alive()) or event.error_kind == "context_window" then
		offer_context_recovery()
	end
end)
smelt.events.on("session_started", function()
	pending_recovery = nil
	recovery_open = false
end)

local now = smelt.time.monotonic_ms
local session = __smelt_internal.session
local state = smelt.state.get("compact")
state.durations = state.durations or {}

local prediction = require("smelt.compact_prediction").new(
	now, state.durations, smelt.state.persistent("compact_prediction"))
smelt.signal.on({
	"session_epoch", "history_epoch", "model", "reasoning", "fast_mode",
	"settings_compact_ahead",
}, prediction.reset)

local function growth_profile()
	return table.concat({
		smelt.signal.get("model") or "",
		smelt.signal.get("reasoning") or "",
		smelt.signal.get("fast_mode") and "fast" or "standard",
	}, ":")
end

-- A summary carries the whole conversation forward, so it defaults to the
-- main model rather than the cheaper one other helpers use.
local function preferred_model()
	return smelt.model.preferred("compact") or smelt.signal.get("model")
end

-- A foreground attempt only supersedes the background job if it changes live history.
local function compaction_guard(background)
	if background then return smelt.guard({ "session", "history" }) end
	return smelt.guard({ "turn", "session", "history" }):latest("compaction")
end

local SUMMARY_PREFIX = smelt.engine.summary_prefix()

-- Circuit breaker. After this many consecutive failed compactions, the
-- plugin stops auto-firing for the rest of the session to avoid burning
-- tokens in a loop. /compact still works (manual override).
local MAX_CONSECUTIVE_FAILURES = 3
local CONTEXT_FAILURE = "This model cannot compact the current history. Run /compact to retry."
local consecutive_failures = state.consecutive_failures or 0

local function set_consecutive_failures(n)
	consecutive_failures = n
	state.consecutive_failures = n
end

local function record_compaction(kind, data)
	prediction.reset()
	state.total = (state.total or 0) + 1
	state[kind] = (state[kind] or 0) + 1
	state.last_phase = data.trigger
	state.last_tokens_before = data.trigger_tokens
	state.last_first_live_message_index = data.first_live_message_index
	set_consecutive_failures(0)
end

local function record_failure()
	state.failures = (state.failures or 0) + 1
	set_consecutive_failures(consecutive_failures + 1)
end

local function trip_circuit_breaker()
	state.failures = (state.failures or 0) + 1
	set_consecutive_failures(MAX_CONSECUTIVE_FAILURES)
end

local function context_failure()
	trip_circuit_breaker()
	recover_context()
	return { action = "abort", message = CONTEXT_FAILURE }
end

local function is_terminal_provider_error(err)
	return err and (err.kind == "quota" or err.kind == "rate_limited")
end

-- Counts a summary that ended without one. Returns the reply for a
-- request that was waiting on it, or nil to let the request proceed.
local function failed(err)
	if err and err.kind == "cancelled" then
		return nil
	end
	if is_terminal_provider_error(err) then
		trip_circuit_breaker()
		return { action = "abort", message = err.message }
	end
	if err and err.kind == "context_window" then
		return context_failure()
	end
	record_failure()
	if err then
		smelt.notify.error("compaction failed: " .. err.message)
	end
	return nil
end

local function content_text(content)
	if type(content) == "string" then
		return content
	end
	local parts = {}
	for _, item in ipairs(type(content) == "table" and content or {}) do
		if type(item) == "table" and type(item.text) == "string" then
			table.insert(parts, item.text)
		end
	end
	return table.concat(parts, "\n")
end

local function keep_recent()
	return math.max(0, math.floor(smelt.settings.compact_keep_recent_groups or 1))
end

local pending

-- Keep the launch identity even when a later turn uses or discards the job.
local function log_job(job, phase, reason)
	local data = job.data
	data.phase, data.reason = phase, reason
	smelt.log.info("compaction", data)
end

local function discard(reason)
	local job = pending
	if not job then return end
	pending = nil
	if job.state == "running" then
		__smelt_internal.engine.__cancel_ask(job.data.ask_id)
		job.data.duration_ms = now() - job.started
	end
	job.state = "discarded"
	if job.finish then job.finish() end
	log_job(job, "discarded", reason)
end

local function invalidate()
	if pending and not pending.guard:alive() then discard("invalidated") end
end

local function dispatch(request, on_response)
	request.messages = request.messages or smelt.session.model_messages()
	return __smelt_internal.engine.__compact(request, on_response)
end

local function start_job(spec, history, instructions)
	local background = spec.kind == "ahead"
	local guard = compaction_guard(background)
	local job = { guard = guard, streamed = "", state = "running", data = spec, started = now() }
	spec.session_id, spec.started_at = smelt.session.id(), smelt.time.now_ms()
	local function stream(text)
		job.streamed = text
		if job.work and job.work:alive() and guard:alive() then
			session._set_compaction_preview(text)
		end
	end
	local model = preferred_model()
	local learn = model and smelt.settings.compact_ahead and not instructions
	local ok, id, first_kept, unsent = pcall(dispatch, {
		messages = history,
		keep_recent = keep_recent(),
		instructions = instructions,
		model = model,
		ahead = background,
		on_delta = function(delta)
			stream(job.streamed .. delta)
		end,
		on_draft_rejected = function()
			stream("")
		end,
	}, function(response, err)
		local summary = not err and response and content_text(response.content) or ""
		if job.state == "discarded" then return end
		spec.duration_ms = now() - job.started
		if not guard:alive() then
			if pending == job then pending = nil end
			job.state = "discarded"
			log_job(job, "discarded", "invalidated")
		elseif summary:match("%S") then
			job.state, job.summary = "ready", summary
			log_job(job, "ready")
			if learn then prediction.duration(model, spec.duration_ms) end
		else
			if pending == job then pending = nil end
			job.state, job.action = "failed", failed(err)
		end
		if job.finish then job.finish() end
		if job.state == "failed" then log_job(job, "failed", err and err.kind or "empty") end
	end)
	if not ok then unsent = id end
	if unsent then
		log_job(job, "failed", "dispatch")
		record_failure()
		if not background then error(unsent, 0) end
		return nil
	end
	if not id then return nil end
	spec.ask_id, spec.first_live_message_index = id, first_kept
	log_job(job, "started")
	return job
end

local function checkpointed_messages(history, summary, first_live_message_index)
	local out = {
		{ role = "user", content = SUMMARY_PREFIX .. "\n" .. summary },
	}
	for i = first_live_message_index, #history do
		table.insert(out, history[i])
	end
	return out
end

-- There is only one active request hook. A new turn can take over the
-- wait without inheriting the cancelled turn's reply or work indicator.
local function install(job, kind, reply, detached)
	if job.work then job.work:remove() end
	local guard, work = smelt.guard("turn"), session._context_recalculation("compacting")
	local triggered, data = now(), job.data
	if kind == "auto" then
		data.trigger = data.kind == "ahead" and "summarize-ahead" or "summarize-pre-request"
	else
		data.trigger = kind == "manual" and "summarize" or "summarize-recovery"
	end
	data.ready_at_trigger = job.state == "ready"
	job.work = work
	session._set_compaction_preview(job.streamed)
	job.finish = function()
		job.work, job.finish = nil, nil
		local current = work:alive() and guard:alive() and job.guard:alive()
		work:remove()
		if not current or job.state == "discarded" then return reply(nil) end
		data.wait_ms = now() - triggered
		if not job.summary then
			session._set_compaction_preview(nil)
			return reply(job.action)
		end

		-- Only the boundary is frozen at launch. The checkpoint retains
		-- the live suffix, including every message appended since then.
		local boundary = data.first_live_message_index
		local installed = not detached and smelt.session.checkpoint({
			kind = "compaction",
			summary = job.summary,
			first_live_message_index = boundary,
			tokens_before = data.trigger_tokens,
			guard = guard,
		})
		if pending == job then
			pending = nil
		elseif installed then
			discard("superseded")
		end
		if not installed and not detached then
			log_job(job, "discarded", "checkpoint-rejected")
			return reply(nil)
		end
		data.target = installed and "session" or "request"
		log_job(job, "installed")
		record_compaction(kind, data)
		if detached then
			session._set_compaction_preview(nil)
			local messages = checkpointed_messages(detached, job.summary, boundary)
			return reply({ action = "replace", messages = messages })
		end
		reply({ action = "replace", source = "model_history" })
	end
	if job.state ~= "running" then job.finish() end
end

-- Nobody runs /compact in an unattended session.
local function automatic()
	return smelt.settings.auto_compact or smelt.settings.unattended
end

-- Only a summary already in flight can use half the remaining headroom.
local function auto_compact_limits()
	if not automatic() then
		return nil
	end
	if consecutive_failures >= MAX_CONSECUTIVE_FAILURES then
		return nil
	end
	local window = smelt.session.status().context.window
	if not window then
		return nil
	end
	local threshold = smelt.settings.compact_threshold
	if not (threshold > 0 and threshold <= 1) then
		threshold = 0.80
	end
	local limit = window * threshold
	return limit, limit + (window - limit) / 2
end

local function is_unchanged_checkpoint_estimate(estimate)
	return estimate and estimate.source == "checkpoint_estimate" and estimate.estimated_delta_tokens == 0
end

-- ── /compact command ──────────────────────────────────────────────────

local function manual(ctx)
	if #ctx.args > 1 then error("usage: /compact [instructions]", 0) end
	set_consecutive_failures(0)
	local history = smelt.session.model_messages()
	if not history or #history == 0 then
		if ctx.source == "control" then error("nothing to compact", 0) end
		return smelt.notify.error("nothing to compact")
	end
	local tokens = smelt.session.status().context.tokens
	local job = start_job({ kind = "manual", started_tokens = tokens }, history, ctx.args[1])
	if not job then
		if ctx.source == "control" then error("nothing old enough to compact", 0) end
		return smelt.notify.info("nothing old enough to compact")
	end
	job.data.trigger_tokens = tokens
	install(job, "manual", function(action)
		if action and action.action == "abort" then smelt.notify.error(action.message) end
	end)
end

-- ── pre-request auto-compaction ───────────────────────────────────────
--
-- Engine invokes this immediately before sending a model request. This
-- is the single normal auto-compact path: it uses the active-context
-- estimate for the request the engine is actually about to send, anchored
-- to the last provider-reported context size when available.

local function prepare_request(request, reply)
	local estimate = request and request.context_estimate
	-- An unchanged checkpoint estimate is the result of this compaction cycle.
	-- Let its immediate retry reach the provider instead of reconsidering the
	-- same history when the estimate remains above the configured threshold.
	if is_unchanged_checkpoint_estimate(estimate) then
		reply(nil)
		return
	end
	local tokens = request and (request.estimated_context_tokens or request.estimated_tokens)
	local limit, ceiling = auto_compact_limits()
	if not (limit and tokens) then
		reply(nil)
		return
	end
	invalidate()
	if tokens < limit then
		if smelt.settings.compact_ahead and not pending then
			local lead = prediction.lead(growth_profile(), preferred_model() or "", tokens, limit)
			if tokens >= limit - lead then
				pending = start_job({
					kind = "ahead", started_tokens = tokens, lead = lead, threshold = limit,
				})
			end
		end
		reply(nil)
		return
	end
	if pending and pending.state == "running" and smelt.settings.compact_ahead and tokens < ceiling then
		reply(nil)
		return
	end
	local job = pending or start_job({
		kind = "foreground", started_tokens = tokens, threshold = limit,
	})
	if not job then return reply(nil) end
	job.data.trigger_tokens = tokens
	job.data.context_estimate = estimate
	install(job, "auto", reply)
end

-- ── mid-turn recovery hook ────────────────────────────────────────────
--
-- Engine invokes this when a provider returns a context-window error
-- mid-turn. Compacts only when `automatic()`: otherwise the hook
-- calls `reply(nil)` immediately so the engine aborts the turn with the
-- standard error. When enabled, compacts the failing request snapshot and
-- hands the engine a shortened replacement request: compaction summary +
-- preserved live suffix.

local function context_limit(messages, reply)
	if not automatic() then
		reply(nil)
		return
	end

	invalidate()
	local live = __smelt_internal.engine._matches_history(messages)
	local tokens = smelt.session.status().context.tokens
	local job = live and pending or start_job({ kind = "recovery", started_tokens = tokens }, messages)
	if not job then return reply(context_failure()) end
	-- A detached request must not overwrite an unrelated session checkpoint.
	job.data.trigger_tokens = tokens
	job.data.context_estimate = nil
	install(job, "recovery", reply, not live and messages)
end

local function reset_session()
	discard("session")
	prediction.reset_session()
	set_consecutive_failures(0)
end

smelt.events.on("unload", function(event)
	discard(event.kind)
end)
smelt.signal.on({ "session_epoch", "history_epoch" }, invalidate)
smelt.events.on("session_started", reset_session)
smelt.cmd.register("compact", manual, {
	description = "compact conversation history",
	headless = true, control = true,
	args = { "<instructions>" },
	busy = "reject",
	home = "session",
})
smelt.engine.on_prepare_request(prepare_request)
smelt.engine.on_context_limit(context_limit)

return { offer_recovery = offer_context_recovery }
