---
title: "Prompts"
description: "Point the smelt coding agent at files with @, attach images, choose how much it may do on its own, and find files without leaving the terminal."
---

# Prompts

Attach files and images, pick a mode, and find files without leaving smelt. See also all
[keys](../reference/keybindings.md) and [commands](../reference/commands.md).

## Attach files

`@` opens a fuzzy file picker, and the file's contents go with your message.

## Attach images

Paste an image, or the path of one, and it lands in the prompt as a `[name.png]`
label. Put the cursor on the label to see the picture above it, or `Ctrl+click`
it (`gf` in vim) to [view it full screen](#view-an-image-full-screen).
The label edits like a single character, so `Delete` removes it.

## Choose how much the agent may do

**Modes** set what the agent may do without asking. Press `Shift+Tab` to change
it. The status bar shows the current one.

| Mode      | What it does                                                                                                               |
| --------- | -------------------------------------------------------------------------------------------------------------------------- |
| **Read**  | Default. Reads run freely, and commands run in a sandbox that may write only temp files. Asks before changing the project. |
| **Plan**  | Read-only. The agent drafts a plan with `present_plan`. Writes are denied except saved plan drafts.                        |
| **Write** | Edits and sandboxed commands inside the workspace run without asking. Anything outside it asks.                            |
| **Yolo**  | Everything runs without asking and without a sandbox.                                                                      |

When a call needs more than the mode allows, smelt shows it, with a diff for
edits. Allow it once, deny it, or allow the tool or path for the rest of the
session. `Tab` adds a note for the agent.

**Write** is enough for most tasks, and [a recipe](../customize/recipes.md#let-the-agent-work-on-its-own)
lets the agent work on its own. Use **Yolo** in a container or VM: the sandbox stops
mistakes, not attacks, so do the same for untrusted prompts, models and MCP servers.

To start in another mode, set it as your [default](../customize/settings.md#model-mode-and-reasoning).
[Permissions](../reference/permissions.md) has every detail.

## Recall a prompt

`Ctrl+R` or `/history` searches your past prompts, with words in any order. `Enter`
or `Tab` puts the whole prompt back for editing, and `Esc` keeps your draft.

## Images, math and diagrams

The agent can show you an image file, such as a plot or a screenshot. LaTeX
math in answers renders as images too:

<figure class="term term--keys" style="--cols: 80; --rows: 24" data-replay="../../assets/replays/graphics.json" aria-label="The agent showing a plot of training and validation loss, then an answer with an equation rendered as an image" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Both need a terminal with Kitty graphics, such as kitty or Ghostty. Elsewhere,
images show as colored blocks and math as text
([Troubleshooting](troubleshooting.md#images-or-math-show-as-blocks-or-text)).

A `mermaid` block is drawn as a diagram made of text, so it works in any terminal:
flowcharts, sequence, class, state, ER, git graph, gantt and pie charts, and mind
maps. One that is too wide or of another type stays as source.

Copying an image copies its path. Copying math or a diagram copies its source.

### View an image full screen

`Ctrl+click` an image or its label, or press `gf` on it in vim. In the transcript,
`Enter` works too, also on a call that read an image file. Unfold a group of calls
first. A call that returned both text and an image shows a `[view image]` label under
its text.

Zooming in shows more detail, up to the resolution of the image itself. On a large
screen a detailed photo can look soft until you zoom in, because smelt limits how much
it sends to the terminal at once.

| Key                         | Action                                                         |
| --------------------------- | -------------------------------------------------------------- |
| `Ctrl` + wheel              | Zoom around the pointer, if your terminal allows it            |
| `+` / `-`                   | Zoom around the center                                         |
| Double-click                | Zoom to 2x at the pointer or return to fit                     |
| Scroll, drag, or arrow keys | Pan                                                            |
| `f`                         | Fit the image to the screen                                    |
| `Esc` or `q`                | Close the image                                                |

## Run a shell command yourself

Start with `!` to run a shell command without the agent: `!git status`. The output
becomes part of the conversation.

To keep the output out of the conversation, use `/shell git log`, or `:!git log` in vim
normal mode. The command opens on a page of its own with a real terminal, so `vim`, `less`
or `sudo` work too, and the agent keeps working behind it. `/shell` alone opens your shell:

<figure class="term term--keys" style="--cols: 84; --rows: 26" data-replay="../../assets/replays/home/shell.json" aria-label="Opening a shell with /shell and committing a change in it" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

The command gets every key, `Ctrl+C` included. To scroll, search or copy its output, press
`Ctrl+\ Ctrl+N`, then `i` to type again. Once the command ended, `Esc` closes the page. This
needs Linux or macOS.
