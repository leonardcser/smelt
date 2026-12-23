---
title: "Integrations"
description:
  "herdr and Rex show what smelt is doing and reopen its sessions after a
  restart."
---

# Integrations

Terminals that reopen your smelt sessions after a restart. `smelt` must be on the `PATH`.

## ![](../assets/integrations/herdr.svg){ .integration-logo } herdr

[herdr](https://herdr.dev) runs coding agents side by side. It shows whether smelt is
idle, working or waiting for you. There is nothing to set up.

## ![](../assets/integrations/rex.webp){ .integration-logo } Rex

[Rex](https://www.superlogical.com/rex) is a terminal that reopens your programs, through
its [Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume).
It only reopens those you trust, so add this to its `init.lua`:

```lua
rex.set("resume.trust.smelt", {
  command = { "smelt", "--resume", rex.match.id },
})
```
