-- When to compact and what to do with the summary. The engine writes the
-- summary (`smelt.engine.compact`); the frontend supplies session, work, and
-- preview operations, and registers the command.
local M = {}

function M.new(host)
	local SUMMARY_PREFIX = host.summary_prefix

	-- Circuit breaker. After this many consecutive failed compactions, the
	-- plugin stops auto-firing for the rest of the session to avoid burning
	-- tokens in a loop. /compact still works (manual override).
	local MAX_CONSECUTIVE_FAILURES = 3
	local CONTEXT_FAILURE = "This model cannot compact the current history. Run /compact to retry."
	local compact_state = host.state
	local consecutive_failures = compact_state.consecutive_failures or 0

	local function set_consecutive_failures(n)
		consecutive_failures = n
		compact_state.consecutive_failures = n
	end

	local function record_compaction(kind, data)
		host.prediction.reset()
		compact_state.total = (compact_state.total or 0) + 1
		compact_state[kind] = (compact_state[kind] or 0) + 1
		compact_state.last_phase = data.trigger
		compact_state.last_tokens_before = data.trigger_tokens
		compact_state.last_first_live_message_index = data.first_live_message_index
		set_consecutive_failures(0)
	end

	local function record_failure()
		compact_state.failures = (compact_state.failures or 0) + 1
		set_consecutive_failures(consecutive_failures + 1)
	end

	local function trip_circuit_breaker()
		compact_state.failures = (compact_state.failures or 0) + 1
		set_consecutive_failures(MAX_CONSECUTIVE_FAILURES)
	end

	local function context_failure()
		trip_circuit_breaker()
		if host.context_failure then
			host.context_failure()
		end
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
			host.notify.error("compaction failed: " .. err.message)
		end
		return nil
	end

	local function set_compaction_preview(summary)
		if host.preview then
			host.preview(summary)
		end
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
		return math.max(0, math.floor(host.settings.compact_keep_recent_groups or 1))
	end

	local pending

	-- Keep the launch identity even when a later turn uses or discards the job.
	local function log_job(job, phase, reason)
		local data = job.data
		data.phase, data.reason = phase, reason
		host.log("compaction", data)
	end

	local function discard(reason)
		local job = pending
		if not job then return end
		pending = nil
		if job.state == "running" then
			host.cancel(job.data.ask_id)
			job.data.duration_ms = host.now() - job.started
		end
		job.state = "discarded"
		if job.finish then job.finish() end
		log_job(job, "discarded", reason)
	end

	local function invalidate()
		if pending and not pending.guard:alive() then discard("invalidated") end
	end

	local function dispatch(request)
		request.messages = request.messages or host.messages()
		return host.compact(request)
	end

	local function start_job(spec, history, instructions)
		local background = spec.kind == "ahead"
		local guard = host.compaction_guard(background)
		local job = { guard = guard, streamed = "", state = "running", data = spec, started = host.now() }
		spec.session_id, spec.started_at = host.session_id(), host.wall_ms()
		local function stream(text)
			job.streamed = text
			if job.work and job.work:alive() and guard:alive() then
				set_compaction_preview(text)
			end
		end
		local model = host.preferred_model()
		local learn = model and host.settings.compact_ahead and not instructions
		local ok, id, first_kept = pcall(dispatch, {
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
			on_response = function(response, err)
				local summary = not err and response and content_text(response.content) or ""
				if job.state == "discarded" then return end
				spec.duration_ms = host.now() - job.started
				if not guard:alive() then
					if pending == job then pending = nil end
					job.state = "discarded"
					log_job(job, "discarded", "invalidated")
				elseif summary:match("%S") then
					job.state, job.summary = "ready", summary
					log_job(job, "ready")
					if learn then host.prediction.duration(model, spec.duration_ms) end
				else
					if pending == job then pending = nil end
					job.state, job.action = "failed", failed(err)
				end
				if job.finish then job.finish() end
				if job.state == "failed" then log_job(job, "failed", err and err.kind or "empty") end
			end,
		})
		if not ok then
			log_job(job, "failed", "dispatch")
			record_failure()
			if not background then error(id) end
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
		local guard, work = host.guard(), host.show_work()
		local triggered, data = host.now(), job.data
		if kind == "auto" then
			data.trigger = data.kind == "ahead" and "summarize-ahead" or "summarize-pre-request"
		else
			data.trigger = kind == "manual" and "summarize" or "summarize-recovery"
		end
		data.ready_at_trigger = job.state == "ready"
		job.work = work
		set_compaction_preview(job.streamed)
		job.finish = function()
			job.work, job.finish = nil, nil
			local current = work:alive() and guard:alive() and job.guard:alive()
			work:remove()
			if not current or job.state == "discarded" then return reply(nil) end
			data.wait_ms = host.now() - triggered
			if not job.summary then
				set_compaction_preview(nil)
				return reply(job.action)
			end

			-- Only the boundary is frozen at launch. The checkpoint retains
			-- the live suffix, including every message appended since then.
			local boundary = data.first_live_message_index
			local installed = not detached and host.checkpoint({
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
				set_compaction_preview(nil)
				local messages = checkpointed_messages(detached, job.summary, boundary)
				return reply({ action = "replace", messages = messages })
			end
			reply({ action = "replace", source = "model_history" })
		end
		if job.state ~= "running" then job.finish() end
	end

	-- Only a summary already in flight can use half the remaining headroom.
	local function auto_compact_limits()
		if not host.settings.auto_compact then
			return nil
		end
		if consecutive_failures >= MAX_CONSECUTIVE_FAILURES then
			return nil
		end
		local window = host.context_window()
		if not window then
			return nil
		end
		local threshold = host.settings.compact_threshold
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

	local function manual(arg)
		set_consecutive_failures(0)
		local history = host.messages()
		if not history or #history == 0 then return host.notify.error("nothing to compact") end
		local tokens = host.context_tokens()
		local job = start_job({ kind = "manual", started_tokens = tokens }, history, arg)
		if not job then return host.notify.info("nothing old enough to compact") end
		job.data.trigger_tokens = tokens
		install(job, "manual", function(action)
			if action and action.action == "abort" then host.notify.error(action.message) end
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
			if host.settings.compact_ahead and not pending then
				local lead = host.prediction.lead(host.growth_profile(), host.preferred_model() or "", tokens, limit)
				if tokens >= limit - lead then
					pending = start_job({
						kind = "ahead", started_tokens = tokens, lead = lead, threshold = limit,
					})
				end
			end
			reply(nil)
			return
		end
		if pending and pending.state == "running" and host.settings.compact_ahead and tokens < ceiling then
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
	-- mid-turn. Honours `settings.auto_compact`: when disabled, the hook
	-- calls `reply(nil)` immediately so the engine aborts the turn with the
	-- standard error. When enabled, compacts the failing request snapshot and
	-- hands the engine a shortened replacement request: compaction summary +
	-- preserved live suffix.

	local function context_limit(messages, reply)
		if not host.settings.auto_compact then
			reply(nil)
			return
		end

		invalidate()
		local live = host.matches_history(messages)
		local tokens = host.context_tokens()
		local job = live and pending or start_job({ kind = "recovery", started_tokens = tokens }, messages)
		if not job then return reply(context_failure()) end
		-- A detached request must not overwrite an unrelated session checkpoint.
		job.data.trigger_tokens = tokens
		job.data.context_estimate = nil
		install(job, "recovery", reply, not live and messages)
	end

	local function reset_session()
		discard("session")
		host.prediction.reset_session()
		set_consecutive_failures(0)
	end

	return {
		manual = manual, prepare_request = prepare_request, context_limit = context_limit,
		discard = discard, invalidate = invalidate, reset_session = reset_session,
	}
end

return M
