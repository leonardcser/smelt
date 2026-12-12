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

	local function record_compaction(kind, phase, before_tokens, first_live_message_index)
		host.prediction.reset()
		compact_state.total = (compact_state.total or 0) + 1
		compact_state[kind] = (compact_state[kind] or 0) + 1
		compact_state.last_phase = phase
		compact_state.last_tokens_before = before_tokens
		compact_state.last_first_live_message_index = first_live_message_index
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

	-- Sends the summary request for the older messages of `history` and
	-- returns its job, or nil when nothing is old enough. The job settles once,
	-- with `job.summary` or `job.err`, and runs its waiters. `guard` scopes it:
	-- once dead, the job no longer streams into the preview.
	local function start_job(history, instructions, guard)
		if not history or #history == 0 then
			return nil
		end
		local job = { guard = guard, streamed = "", waiters = {} }
		local function stream(text)
			job.streamed = text
			if job.work and job.work:alive() and guard:alive() then
				set_compaction_preview(text)
			end
		end
		local model = host.preferred_model()
		local started = host.now()
		local learn = model and host.settings.speculative_compaction and host.settings.compact_ahead_tokens == 0
			and not instructions
		local id, first_kept = host.compact({
			messages = history,
			keep_recent = keep_recent(),
			instructions = instructions,
			model = model,
			on_delta = function(delta)
				stream(job.streamed .. delta)
			end,
			on_draft_rejected = function()
				stream("")
			end,
			on_response = function(response, err)
				local summary = not err and response and content_text(response.content) or ""
				job.settled = true
				job.summary = summary ~= "" and summary or nil
				job.err = err
				job.duration_ms = host.now() - started
				if learn and job.summary and guard:alive() then
					host.prediction.duration(model, job.duration_ms)
				end
				local waiters = job.waiters
				job.waiters = {}
				for _, waiter in ipairs(waiters) do
					waiter()
				end
			end,
		})
		if not id then
			return nil
		end
		job.first_live_message_index = first_kept
		return job
	end

	-- Waits for `job` with the compacting work and its preview showing, then
	-- calls `done(summary, err, first_live_message_index)`. Cancelling the work
	-- or the job's guard dying ends it as cancelled.
	local function await_job(job, done)
		local work = host.show_work()
		job.work = work
		set_compaction_preview(job.streamed)
		local function finish()
			job.work = nil
			local current = work:alive() and job.guard:alive()
			work:remove()
			local summary = current and job.summary or nil
			local err = current and job.err or nil
			if not current then
				err = { kind = "cancelled", message = "compaction superseded" }
			elseif err then
				if is_terminal_provider_error(err) then
					set_consecutive_failures(MAX_CONSECUTIVE_FAILURES)
				elseif err.kind ~= "cancelled" and err.kind ~= "context_window" then
					host.notify.error("compaction failed: " .. err.message)
				end
			end
			if not summary and current then
				set_compaction_preview(nil)
			end
			done(summary, err, summary and job.first_live_message_index or nil)
		end
		if job.settled then
			finish()
		else
			table.insert(job.waiters, finish)
		end
	end

	-- Summarizes the older messages of `history` in the foreground, then calls
	-- `done(summary, err, first_live_message_index)`. Returns false, without
	-- calling `done`, when nothing is old enough.
	local function summarize(history, instructions, done)
		local job = start_job(history, instructions, host.compaction_guard({ outlive_turn = false }))
		if not job then
			return false
		end
		await_job(job, done)
		return true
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

	local function emit_event(phase, before_tokens, after_tokens, extra)
		local data = { phase = phase }
		if before_tokens then
			data.before_tokens = before_tokens
		end
		if after_tokens then
			data.after_tokens = after_tokens
		end
		if before_tokens and after_tokens then
			data.saved_tokens = math.max(0, before_tokens - after_tokens)
		end
		if extra then
			for k, v in pairs(extra) do
				data[k] = v
			end
		end
		host.log("compaction", data)
	end

	local function run_compact(opts)
		local history = host.messages()
		if not history or #history == 0 then
			host.notify.error("nothing to compact")
			return
		end
		-- A model switch invalidates provider usage, but must not prevent a
		-- manual retry. Leave usage unknown rather than reuse another model's count.
		local before_tokens = host.context_tokens()

		local guard = host.guard()
		local started = summarize(
			history,
			opts and opts.instructions,
			function(summary, err, first_live_message_index)
				if err and err.kind == "cancelled" then
					return
				end
				if is_terminal_provider_error(err) then
					trip_circuit_breaker()
					host.notify.error(err.message)
					return
				end
				if not summary then
					if err and err.kind == "context_window" then
						host.notify.error(context_failure().message)
					else
						record_failure()
					end
					return
				end
				local installed = host.checkpoint({
					kind = "compaction",
					summary = summary,
					first_live_message_index = first_live_message_index,
					tokens_before = before_tokens,
					guard = guard,
				})
				if not installed then
					return
				end
				record_compaction("manual", "summarize", before_tokens, first_live_message_index)
				emit_event("summarize", before_tokens, nil, {
					first_live_message_index = first_live_message_index,
				})
			end
		)
		if not started then
			host.notify.info("nothing old enough to compact")
		end
	end

	-- Context tokens at which auto-compaction fires, or nil while it cannot.
	local function auto_compact_limit()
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
		return window * threshold
	end

	local function is_unchanged_checkpoint_estimate(estimate)
		return estimate and estimate.source == "checkpoint_estimate" and estimate.estimated_delta_tokens == 0
	end

	-- Installs the summary of `job`, or of a fresh foreground job when `job`
	-- is nil, as the live session's checkpoint. Calls `done(replaced, err)`.
	local function compact_live_session(job, before_tokens, phase, opts, done)
		local triggered = host.now()
		local function install(summary, err, first_live_message_index)
			if opts and opts.guard and not opts.guard:alive() then
				done(nil, nil)
				return
			end
			if err and err.kind == "cancelled" then
				done(nil, err)
				return
			end
			if not summary then
				if is_terminal_provider_error(err) then
					trip_circuit_breaker()
				elseif not (err and err.kind == "context_window") then
					record_failure()
				end
				done(nil, err)
				return
			end
			local installed = host.checkpoint({
				kind = "compaction",
				summary = summary,
				first_live_message_index = first_live_message_index,
				tokens_before = before_tokens,
				guard = opts and opts.guard or nil,
			})
			if not installed then
				done(nil)
				return
			end
			record_compaction("auto", phase, before_tokens, first_live_message_index)
			emit_event(phase, before_tokens, nil, {
				first_live_message_index = first_live_message_index,
				wait_ms = host.now() - triggered,
				duration_ms = job and job.duration_ms,
				lead = job and job.lead,
				retained_tokens = job and before_tokens - job.tokens,
			})
			done(true)
		end
		if job then
			await_job(job, install)
		elseif not summarize(host.messages(), nil, install) then
			done(nil)
		end
	end

	-- ── /compact command ──────────────────────────────────────────────────

	local function manual(arg)
		set_consecutive_failures(0)
		run_compact({ instructions = arg })
	end

	-- ── compaction ahead of the threshold ─────────────────────────────────
	--
	-- Freeze the lead at launch. A changing forecast must not invalidate an
	-- otherwise usable summary while history grows in the background.
	local ahead

	local function ahead_lead(tokens, limit)
		local fixed = math.max(0, math.floor(host.settings.compact_ahead_tokens or 0))
		if fixed > 0 or not host.settings.speculative_compaction then
			return fixed
		end
		return host.prediction.lead(host.growth_profile(), host.preferred_model() or "", tokens, limit)
	end

	local function discard(reason)
		if ahead and (ahead.summary or not ahead.settled) then
			emit_event("ahead-discarded", ahead.tokens, nil, {
				reason = reason,
				lead = ahead.lead,
				duration_ms = ahead.duration_ms,
				ready = ahead.summary ~= nil,
			})
		end
		ahead = nil
	end

	local function live_ahead()
		if ahead and not ahead.guard:alive() then
			discard("invalidated")
		end
		return ahead
	end

	-- Starts the background job. One that cannot start or fails stays until
	-- the next compaction, so later requests do not retry it.
	local function start_ahead(tokens, lead)
		local guard = host.compaction_guard({ outlive_turn = true })
		local ok, job = pcall(start_job, host.messages(), nil, guard)
		if not ok then
			emit_event("ahead-failed", tokens, nil, { error = tostring(job) })
		end
		ahead = ok and job or { guard = guard, settled = true }
		ahead.tokens = tokens
		ahead.lead = lead
		if ok and job then
			emit_event("ahead-start", tokens, nil, { first_live_message_index = job.first_live_message_index, lead = lead })
			table.insert(job.waiters, function()
				if job.err then
					emit_event("ahead-failed", tokens, nil, { error_kind = job.err.kind })
				end
			end)
		end
	end

	-- The background job worth installing at `tokens`: one with a summary or
	-- on its way to one, whose kept tail is within twice the lead and half the
	-- threshold `limit`, so the compacted context stays well below it.
	local function usable_ahead(tokens, limit)
		local job = live_ahead()
		if job and job.settled and not job.summary then
			ahead = nil
			return nil
		end
		if job and tokens - job.tokens > math.min(2 * job.lead, limit / 2) then
			emit_event("ahead-discarded", tokens, nil, { started_tokens = job.tokens })
			ahead = nil
			return nil
		end
		return job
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
		local estimated_tokens = request and (request.estimated_context_tokens or request.estimated_tokens)
		local limit = auto_compact_limit()
		if not (limit and estimated_tokens) then
			reply(nil)
			return
		end
		if estimated_tokens < limit then
			local lead = ahead_lead(estimated_tokens, limit)
			if lead > 0 and estimated_tokens >= limit - lead and not live_ahead() then
				start_ahead(estimated_tokens, lead)
			end
			reply(nil)
			return
		end
		local job = usable_ahead(estimated_tokens, limit)
		emit_event("trigger-pre-request", estimated_tokens, nil, {
			estimate_source = estimate and estimate.source or nil,
			provider_context_tokens = estimate and estimate.provider_context_tokens or nil,
			estimated_delta_tokens = estimate and estimate.estimated_delta_tokens or nil,
			snapshot_history_len = estimate and estimate.latest_snapshot_history_len or nil,
			current_history_len = estimate and estimate.current_history_len or nil,
		})
		local guard = host.guard()
		local phase = job and "summarize-ahead" or "summarize-pre-request"
		compact_live_session(job, estimated_tokens, phase, { guard = guard }, function(replaced, err)
			-- A turn that moves on while waiting leaves the job for the next one.
			if job and ahead == job and (replaced or (job.settled and not job.summary)) then
				ahead = nil
			end
			if err and err.kind == "context_window" then
				reply(context_failure())
				return
			end
			if is_terminal_provider_error(err) then
				reply({ action = "abort", message = err.message })
				return
			end
			if not replaced then
				reply(nil)
				return
			end
			reply({ action = "replace", source = "model_history" })
		end)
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

		local guard = host.guard()
		local started = summarize(messages, nil, function(summary, err, first_live_message_index)
			if not guard:alive() then
				reply(nil)
				return
			end
			if err and err.kind == "cancelled" then
				reply(nil)
				return
			end
			if is_terminal_provider_error(err) then
				trip_circuit_breaker()
				reply({ action = "abort", message = err.message })
				return
			end
			if not summary then
				if err and err.kind == "context_window" then
					reply(context_failure())
				else
					record_failure()
					reply(nil)
				end
				return
			end
			local installed = host.checkpoint({
				kind = "compaction",
				summary = summary,
				first_live_message_index = first_live_message_index,
				guard = guard,
			})
			set_compaction_preview(nil)
			record_compaction("recovery", "summarize-recovery", 0, first_live_message_index)
			emit_event("summarize-recovery", 0, 0, {
				first_live_message_index = first_live_message_index,
			})
			if installed then
				reply({ action = "replace", source = "model_history" })
			else
				-- Detached requests have no canonical session boundary to checkpoint.
				local replacement = checkpointed_messages(messages, summary, first_live_message_index)
				reply({ action = "replace", messages = replacement })
			end
		end)
		if not started then
			reply(context_failure())
		end
	end

	return { manual = manual, prepare_request = prepare_request, context_limit = context_limit, discard = discard }
end

return M
