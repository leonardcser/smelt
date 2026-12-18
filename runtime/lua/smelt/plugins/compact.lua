-- Compacts older history while preserving a live recent suffix.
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
			local pad = require("smelt.chrome.frame").pad("sheet")
			return require("smelt.widgets.choices").choose({
				name = TARGET, title = "context full", context = smelt.signal.get("model"),
				subject = {
					pad_left = pad, pad_right = pad,
					lines = { { { text = "this model cannot compact the history", style = { fg = false, bold = true } } } },
				},
				items = {
					{ label = "keep session", desc = "nothing changes", action = "keep" },
					{ label = "retry compaction", desc = "summarize older turns again", action = "retry" },
					{ label = "archive and continue", desc = "save the history, start fresh", action = "archive" },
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

local function context_failure()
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

local state = smelt.state.get("compact")
state.durations = state.durations or {}

local history
local prediction = require("smelt.compact_prediction").new(smelt.time.monotonic_ms, state.durations, function()
	history = history or __smelt_internal.state.__load("compact_prediction")
	return history
end, function(key, value)
	local ok, result = pcall(__smelt_internal.state.__compact_sample, key, value)
	if ok then
		history = result
	else
		smelt.log.info("compaction-prediction", { phase = "sample-save-failed", session_id = smelt.session.id() })
	end
	return ok
end)
smelt.signal.on({
	"session_epoch", "history_epoch", "model", "reasoning", "fast_mode",
	"settings_compact_ahead",
}, prediction.reset)

local compact = require("smelt.compact").new({
	prediction = prediction,
	now = smelt.time.monotonic_ms,
	growth_profile = function()
		return table.concat({
			smelt.signal.get("model") or "",
			smelt.signal.get("reasoning") or "",
			smelt.signal.get("fast_mode") and "fast" or "standard",
		}, ":")
	end,
	summary_prefix = smelt.engine.summary_prefix(),
	state = state,
	settings = smelt.settings,
	notify = smelt.notify,
	log = smelt.log.info,
	session_id = smelt.session.id,
	wall_ms = smelt.time.now_ms,
	cancel = __smelt_internal.engine._cancel_summary,
	matches_history = __smelt_internal.engine._matches_history,
	context_failure = context_failure,
	compact = smelt.engine.compact,
	-- A summary carries the whole conversation forward, so it defaults to the
	-- main model rather than the cheaper one other helpers use.
	preferred_model = function()
		return smelt.model.preferred("compact") or smelt.signal.get("model")
	end,
	messages = smelt.session.model_messages,
	context_tokens = function()
		return smelt.session.status().context.tokens
	end,
	context_window = function()
		return smelt.session.status().context.window
	end,
	checkpoint = smelt.session.checkpoint,
	guard = function()
		return smelt.guard("turn")
	end,
	preview = __smelt_internal.session._set_compaction_preview,
	show_work = function()
		return __smelt_internal.session._context_recalculation("compacting")
	end,
	-- A foreground attempt only supersedes the background job if it changes live history.
	compaction_guard = function(background)
		if background then return smelt.guard({ "session", "history" }) end
		return smelt.guard({ "turn", "session", "history" }):latest("compaction")
	end,
})

smelt.events.on("unload", function(event)
	compact.discard(event.kind)
end)
smelt.signal.on({ "session_epoch", "history_epoch" }, compact.invalidate)
smelt.events.on("session_started", compact.reset_session)
smelt.cmd.register("compact", compact.manual, {
	desc = "compact conversation history",
	args = { "<instructions>" },
	busy = "reject",
})
smelt.engine.on_prepare_request(compact.prepare_request)
smelt.engine.on_context_limit(compact.context_limit)

return { offer_recovery = offer_context_recovery }
