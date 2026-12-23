---
title: "Prompts and review"
description: "Point the smelt coding agent at files with @, attach images, choose how much it may do on its own, and review its changes without leaving the terminal."
---

# Prompts and review

Give the agent the right context, decide what it may do without asking, and
check what it changed. Every key is in [Keybindings](../reference/keybindings.md)
and every command in [Commands](../reference/commands.md).

## Point the agent at code

Type `@` and a path to open a fuzzy file picker. The file's contents go with
your message:

```
explain @src/main.rs
```

Use as many `@` references as you like. A file attached twice is sent once.

Paste a stack trace, a diff or a spec and the prompt grows to fit, then scrolls
inside its own box. You can edit it all before you send.

For rules the agent should always follow in a project, put them in
[`AGENTS.md`](../customize/agent.md#instructions-agentsmd).

## Attach images

Paste an image, or the path of an image file, and it lands in the prompt as a
`[name.png]` label. Use it for screenshots of UI bugs or design mock-ups. Put
the cursor on the label to see the picture above it, or `Ctrl+click` the label
(`gf` in vim) to [view it full screen](../reference/tools.md#full-screen-image-viewer).
The label edits like a single character: `Delete` (or `x` in vim) removes it, and
cut and paste moves it with its image.

## Choose how much the agent may do

**Modes** set what the agent may do without asking. Press `Shift+Tab` to cycle
them. The status bar shows the current one.

| Mode      | What it does                                                                                                               |
| --------- | -------------------------------------------------------------------------------------------------------------------------- |
| **Read**  | Default. Reads run freely, and commands run in a sandbox that may write only temp files. Asks before changing the project. |
| **Plan**  | Read-only. The agent drafts a plan with `present_plan`. Writes are denied except saved plan drafts.                        |
| **Write** | Edits and sandboxed commands inside the workspace run without asking. Anything outside it asks.                            |
| **Yolo**  | Everything runs without asking and without a sandbox.                                                                      |

For bigger changes, start in **Plan**, read the plan, then switch to **Write**.
Start in a mode with `--mode`, and pick which modes `Shift+Tab` cycles with
`--mode-cycle`.

When a call needs more than the mode allows, a confirm dialog shows it, with a
diff for edits. Allow it once, deny it, or allow the tool or path for the rest
of the session. `Tab` adds a note for the agent.

### Let it work on its own

- **Narrow:** **Write** mode runs edits and commands inside the workspace in the
  sandbox without asking.
  [Recipes](../customize/recipes.md#let-the-agent-work-on-its-own) has a ready
  setup.
- **Broad:** **Yolo** mode runs everything without asking.
- **Unattended:** run [headless](headless.md) in scripts and CI. Nothing can
  ask, so anything that would ask is denied.

The sandbox guards files against mistakes and keeps credentials out of reach
(see [path rules](../reference/permissions.md#path-rules)). The network stays
open, so for untrusted prompts, models or MCP servers, run smelt in a container
or VM. [Permissions](../reference/permissions.md) has the details.

## Work across projects

Run `/workspace add` to include another checkout in `/files`, `/search` and `@`
completion. Type part of its name to find Git checkouts below your home
directory (or your own [search roots](../customize/settings.md#directory-roots)),
or start with `~`, `/` or `..` to browse any directory. `Tab` steps
into the selected one. You can also give the path:
`/workspace add ../backend`. Use `/workspace` to switch the active project
or `/workspace remove` to detach one. With several repositories, `/diff`
shows a repository bar. Click a name or use `Alt-j` and `Alt-k` to switch
without changing directories. Git actions affect the displayed repository.

In `/files` or `@` completion, type a project label followed by `/` to
narrow the results, for example `backend/main.rs`. If two checkouts share
a name, use the longer label shown in `/workspace`, such as `one/app/`.

Use `/access add` instead if the agent only needs to write to a directory in
Write mode. `/access read` applies the read path rule (writes require full
access). Both open the same picker, over all directories, or take a path.
`/access remove` revokes a directory grant. Grants do not add search results
or load project configuration.

A project is accessible as long as it is attached: adding it allows its
directory, and removing it takes that access away. `/access` lists projects
next to the grants. If you also granted access to the same path, remove that
grant separately.

Attachments and grants last for the running session. Adding a project
includes its linked worktrees in workspace permissions, but only the selected
checkout in searches. It does not trust its Lua configuration.

To let the agent manage membership, opt in from `init.lua`:

```lua
require("smelt.plugins.workspace")
```

The interactive `workspace` tool can list projects, add a project root or
remove an inactive project. For example, ask "Add ../backend to my workspace."
Changes follow the tool permission policy. Adding a project outside the
writable workspace normally asks for approval. It does not change the working
directory or manage `/access` grants.

## Review changes

`/diff` shows what changed in the working tree. Stage, commit and push from the
same viewer, or switch to the branch or the commit history:

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/diff.json" aria-label="Reviewing the working tree changes with /diff" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

See [Diff viewer](../reference/commands.md#diff-viewer) for every view and key.
`smelt diff` opens the same viewer without an agent session.

## Recall a prompt

`Ctrl-R` or `/history` searches your past prompts. Words can appear in any
order. Literal matches come before short forms such as `cmit` for `commit`.
The picker shows the matching line. `Enter` or `Tab` restores the whole prompt
for editing, and `Esc` keeps your draft.

## Find and open files

`/files` searches file names in the workspace, including untracked files that
are not ignored. Use a fuzzy path or type words in any order: `lua resume`
finds `runtime/lua/smelt/dialogs/resume.lua`.

`/search` searches file contents and shows each match in a
preview. Add `--git` (`-g`) to either for Git-tracked files only, and
`--regex` (`-e`) to read a `/search` query as a regular expression. See
[File search](../customize/settings.md#file-search) to choose what they list.

`Enter` opens a file inside smelt, at the match for `/search`. `q` takes you
back to the results. Ctrl-click a path in the transcript (`gf` in Vim), press
`o` on a file in `/diff`, or run `/open src/main.rs:42:5` to jump straight to
source. Lines and columns start at 1. `/open` without a path lists recent
files, which reopen at their last position.

Type `/edit` or `/open` followed by a space to fuzzy-find files. For example,
type `/edit mnrs` and press `Enter` to edit `src/main.rs`, or `Tab` to fill it
in without running the command. A path typed in full always comes first. To
create a file whose name resembles an existing one, press `Esc` to hide the
suggestions, then `Enter`. Start with `./`, `../`,
`~/` or `/` to browse a directory instead. `/cwd`, `/workspace` and `/access`
suggest directories where they take a path. `/diff` suggests both files and
directories after `--`.

- `i` edits the file. `/edit PATH` opens directly for editing and can create a
  new file. Press `Ctrl-S` to write, `Alt-Q` to close or `Alt-Shift-D` to
  discard changes and close. In Vim, use `:w`,
  `:q`, `:wq`, `:q!` (discard) and `:e!` (reload from disk).
- `a` inserts the current line or selected lines into your draft without
  sending it. In an editor use `Alt-A`.
- `p` pins the file beside the conversation. Press it again in the sidebar
  to expand. In an editor use `Alt-P`.
- `o` in the viewer hands off to `$VISUAL`, then `$EDITOR`, then `vi`. Set
  `smelt.settings.editor.default = "external"` in `init.lua` to use your
  editor for links, picker results and full-screen prompt editing. `/open`
  and `/edit` stay internal.

`Ctrl-X Ctrl-E` edits the prompt full screen. `Ctrl-S` returns the draft to the
prompt without submitting it. Choose **edit** in a plan review to revise the
plan before deciding whether to approve it.

Images, PDFs and other binary files open in your system's default application.
Previews show up to 16 MiB. Editing requires complete UTF-8 text up to 2 MiB
with consistent line endings. smelt refreshes clean files on disk changes.
If the agent changes a file with unsaved edits, saving fails instead of
overwriting the agent's work. Copy your edits before reloading.

Local saves write a temporary file in the destination directory, then replace
the original, so other programs never read a half-written file. Symlinks keep
pointing at the edited target. smelt writes the original in place when
replacing it would break hard links or change its owner, or when the directory
is not writable.

## Images, math and diagrams

The agent can show you an image file, such as a screenshot or a chart. LaTeX
math in answers renders as images too:

<figure class="term term--keys" style="--cols: 80; --rows: 24" data-replay="../../assets/replays/graphics.json" aria-label="An answer with the gradient descent and Adam update equations rendered as images, then the agent showing a plot of the lamp discount inline" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Both need a terminal with Kitty graphics, such as kitty or Ghostty. Elsewhere,
images show as colored half-blocks and math as Unicode text. Copying an image
copies its path, and copying an equation copies its LaTeX source. If graphics do
not show, see
[Troubleshooting](troubleshooting.md#images-or-math-show-as-blocks-or-text).

A `mermaid` code block in an answer is drawn as a diagram: flowcharts with
subgraphs, sequence, class, state, ER and git graph diagrams, gantt and pie
charts, and mind maps. Diagrams are text, so they work in any terminal.
Flowcharts keep colors set with `style`, `classDef` or `linkStyle`: `stroke`
colors borders and edges, `fill` backgrounds and `color` text. A diagram that
is still streaming, too wide or of an unsupported type stays as source.
Copying it copies its Mermaid source.

## Run a shell command yourself

Start a line with `!` to run a shell command without the agent: `!git status`.
The output appears in the conversation, which is cheaper than asking the agent
to run it.

To keep the output out of the conversation, run `/shell git log`, or `:!git log`
from Vim Normal mode. The command gets a page of its own with a real terminal, so
programs such as `vim`, `less` or `sudo` work, and the agent keeps working behind
it. The command gets every key while it runs, `Ctrl+C` included. Once it ended,
`Esc` closes the page. `/shell` alone opens your `$SHELL`. This needs Linux or
macOS.
