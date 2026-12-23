---
title: "Custom slash commands"
description: "Add your own smelt slash commands as Markdown prompt templates or Lua functions, in your config or per project."
---

# Custom commands

Add your own `/commands`: a prompt in Markdown, or a function in Lua.

## Markdown commands

Put a file in `~/.config/smelt/commands/`, or in `.smelt/commands/` for one project. Its
name is the command, and its text the prompt. This is `commit.md`:

```markdown
---
description: commit staged changes
model: openai/gpt-6-luna
reasoning_effort: low
---

Create a conventional commit for the staged changes.

Staged diff:

!`git diff --cached`

Recent commits for style reference:

!`git log --oneline -5`
```

`/commit` sends the prompt with the output of the shell commands in it. What you type
after it is added at the end, as in `/commit fix typos`.

### Frontmatter

All fields are optional.

| Field                                                      | Description                                                                          |
| ---------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| `description`                                              | Shown in the `/` picker                                                              |
| `model`                                                    | Model for this command. Prefer `provider/model`; a bare name works when unambiguous  |
| `provider`                                                 | Provider used to resolve a bare `model`                                              |
| `temperature`, `top_p`, `top_k`, `min_p`, `repeat_penalty` | Sampling overrides                                                                   |
| `reasoning_effort`                                         | Reasoning level supported by the selected model                                      |
| `override`                                                 | When true, replaces a built-in command of the same name                              |
| `agent_skill`                                              | When true, also expose the command as a loadable [skill](../reference/api/skills.md) |

Frontmatter cannot change [tool permissions](../reference/permissions.md).

### Shell commands

- Inline: `` !`command` `` is replaced by the command's output.
- Fenced: a ` ```! ` code block is replaced by its output.
- Escape: write `` \!`command` `` to keep it literal; the backslash is dropped.

The model also sees the exit code.

## Lua commands

To open a dialog, change a setting or run other commands, register a function instead. See
[Slash commands](../extend/commands-and-events.md#slash-commands).
