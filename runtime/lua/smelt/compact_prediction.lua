-- Learn from pre-request estimates, not audit records. Only summary durations
-- and growth rates survive a session; clocks and token counts are local.
local M = {}

local function observe(samples, value, limit)
	samples = samples or {}
	table.insert(samples, value)
	if #samples > limit then
		table.remove(samples, 1)
	end
	return samples
end

local function quantile(samples, p)
	local sorted = { table.unpack(samples) }
	table.sort(sorted)
	return sorted[math.ceil(#sorted * p)]
end

-- `session` holds the summary durations the current session has seen, by model.
-- `store` is the `smelt.state.Store` of samples shared by every session.
function M.new(now, session, store)
	local last, recent
	local function sample(key, value)
		local ok, err = pcall(store.update, store, key, function(samples)
			return observe(samples, value, 32)
		end)
		if not ok then
			smelt.log.warn("compaction-prediction", { phase = "sample-save-failed", error = tostring(err) })
		end
	end
	local function reset()
		last, recent = nil, nil
	end
	local function reset_session()
		reset()
		for model in pairs(session) do
			session[model] = nil
		end
	end

	local function duration(model, elapsed)
		if elapsed > 0 then
			sample("duration:" .. model, elapsed)
			session[model] = observe(session[model], elapsed, 3)
		end
	end

	local function lead(model, summary_model, tokens, limit)
		local history = store:all()
		-- Summary length, and so its duration, differs far more between
		-- sessions than within one.
		local durations = session[summary_model] or history["duration:" .. summary_model] or {}
		local horizon = quantile(durations, 0.5) or 90000
		local key = "growth:" .. model
		local t = now()
		-- Sample non-overlapping windows. Ignore long pauses rather than
		-- learning that a session waiting for input generates tokens slowly.
		if not last or last.key ~= key or tokens < last.tokens or t - last.time > 2 * horizon then
			reset()
		elseif t - last.time >= horizon then
			local rate = (tokens - last.tokens) / (t - last.time)
			if recent then
				-- Fit the upper quantile of the residual after the contribution
				-- of the preceding window, not the window being predicted.
				sample(key, rate - 0.2 * recent)
				history = store:all()
			end
			recent = rate
			last = nil
		end
		last = last or { key = key, time = t, tokens = tokens }

		local samples = history[key] or {}
		local cold = math.min(25000, limit / 8)
		local residual = quantile(samples, 0.9)
		if not residual then
			return math.floor(cold)
		end
		local predicted = residual * horizon + 0.2 * (recent and recent * horizon or cold)
		local weight = math.min(1, #samples / 8)
		return math.floor(math.min(limit / 4, math.max(0, cold + weight * (predicted - cold))))
	end

	return { lead = lead, duration = duration, reset = reset, reset_session = reset_session }
end

return M
