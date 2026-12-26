-- Mode-aware keybind example.
-- <M-y> copies the conversation when in the transcript window,
-- or copies the prompt text when in the prompt window.

smelt.keymap.set("n", "<M-y>", function()
    local win = smelt.focus()
    if win == "transcript" then
        smelt.spawn(function()
            local page, err = smelt.sessions.current():conversation()
            if not page then
                smelt.notify.error(err)
                return
            end
            local texts = {}
            for _, row in ipairs(page.rows) do
                texts[#texts + 1] = row.text
            end
            if #texts > 0 then
                smelt.clipboard.write(table.concat(texts, "\n\n"))
                smelt.notify.info("conversation copied")
            end
        end)
    elseif win == "prompt" then
        local text = smelt.prompt.text()
        if #text > 0 then
            smelt.clipboard.write(text)
            smelt.notify.info("prompt copied")
        end
    end
end)
