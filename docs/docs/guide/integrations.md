---
title: "Integrations"
description:
  "herdr and Rex show what smelt is doing and reopen its sessions after a
  restart."
---

# Integrations

These workspaces reopen a smelt session with `smelt --resume` after they
restart, so `smelt` must be on the `PATH` of the reopened pane.

## ![](../assets/integrations/herdr.svg){ .integration-logo } herdr

[herdr](https://herdr.dev) runs coding agents side by side in one terminal
workspace. In a herdr pane, herdr shows whether smelt is idle, working or waiting
on you, and reopens the session after a herdr restart. There is nothing to set
up.

## ![](../assets/integrations/rex.webp){ .integration-logo } Rex

[Rex](https://www.superlogical.com/rex) is a terminal that reopens programs after
it restarts. smelt reports its session through the
[Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume),
which other terminals can support too. Rex reopens only trusted programs, so add
this rule to its `init.lua`:

```lua
rex.set("resume.trust.smelt", {
  command = { "smelt", "--resume", rex.match.id },
})
```
