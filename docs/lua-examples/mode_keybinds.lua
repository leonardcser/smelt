-- Mode-aware keybind example.
-- <M-y> copies the last reply when in the transcript window,
-- or copies the prompt text when in the prompt window.

smelt.keymap.set("n", "<M-y>", function()
    local win = smelt.focus()
    if win == "transcript" then
        smelt.cmd.run("copy")
    elseif win == "prompt" then
        local text = smelt.prompt.text()
        if #text > 0 then
            smelt.clipboard.write(text)
            smelt.notify.info("prompt copied")
        end
    end
end)
