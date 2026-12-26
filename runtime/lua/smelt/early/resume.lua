-- Declare the `--resume` CLI flag. Acted on by the launch `ready` handler in
-- `smelt/dialogs/resume.lua` when it is "", and by the start of smelt with
-- the ID of a session. Lives in the early phase so argv parsing sees the flag.

smelt.cli.register_flag({
  name = "resume",
  short = "r",
  kind = "string",
  value_optional = true,
  description = "Resume a saved session by id, or open the picker when no id is given",
})
