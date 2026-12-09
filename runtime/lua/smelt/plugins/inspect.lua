-- Optional plugin: `/inspect` opens a local web UI for browsing sessions,
-- their history, and provider request/response audit data.

local M = {}

-- Start the inspector server off the main thread and return its URL, or
-- return nil plus an error string on failure.
function smelt.inspect.start()
	local result = smelt.task.external(function(id)
		__smelt_internal.inspect.__start(id)
	end)
	if result.ok then
		return result.url
	end
	return nil, result.error
end

-- Stop the running inspector server.
function smelt.inspect.stop()
	local result = smelt.task.external(function(id)
		__smelt_internal.inspect.__stop(id)
	end)
	return result.ok, result.error
end

function M.setup()
	smelt.cmd.register("inspect", function(_arg)
		local url, err = smelt.inspect.url()
		if not url then
			url, err = smelt.inspect.start()
		end
		if url then
			local opened = smelt.os.open_url(url)
			if opened.opened then
				smelt.notify.info("Opened UI: " .. url, "inspect")
			elseif opened.error then
				smelt.notify.error("UI: " .. url .. " (could not open browser: " .. opened.error .. ")", "inspect")
			elseif opened.reason then
				smelt.notify.info("UI: " .. url .. " (browser auto-open unavailable: " .. opened.reason .. ")", "inspect")
			else
				smelt.notify.info("UI: " .. url, "inspect")
			end
		else
			smelt.notify.error(err or "failed to start server", "inspect")
		end
	end, {
		desc = "Open the session inspector web UI in a browser.",
		args = {},
	})
end

M.setup()
return M
