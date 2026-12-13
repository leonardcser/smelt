local transcript, layout = smelt.transcript, smelt.layout

-- One header line per tool call. Expand a block to see its output or diff.
smelt.settings.transcript = {
  view = { blocks = { tool = "collapsed" } },
}

-- Hide thinking.
transcript.set_renderer(function() return layout.empty() end, { part = "thinking" })

-- Fold each run of related calls into one group, even across hidden thinking.
local groups = {
  explore = { "read_file", "grep", "glob", "outline", "find_symbol" },
  edit = { "edit_file", "write_file" },
  execute = { "bash", "read_process_output" },
}
for name, tools in pairs(groups) do
  transcript.groups.register({
    name = name,
    default_view = "collapsed",
    selector = { kind = "tool", names = tools },
    through = { { kind = "thinking" } },
  })
end
