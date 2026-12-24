---
title: "Slash commands reference"
description: "All built-in smelt slash commands, with descriptions."
---

# Commands

Type `/` to search the commands. Add your own with
[Custom commands](../customize/commands.md).

## Conversation

| Command                               | Description                                                                                   |
| ------------------------------------- | --------------------------------------------------------------------------------------------- |
| `/new`, `/clear`                      | Start a new conversation                                                                      |
| `/resume`                             | [Resume a saved session](../guide/sessions.md#resume-a-session)                               |
| `/fork`, `/branch`                    | Copy this session into a new one                                                              |
| `/rewind`                             | [Go back to an earlier turn](../guide/sessions.md#rewind-to-an-earlier-turn) (also `Esc Esc`) |
| `/compact [instructions]`             | [Summarize older history now](../guide/sessions.md#long-conversations)                        |
| `/btw <question>`                     | [Ask a side question](../guide/sessions.md#ask-a-side-question)                               |
| `/goal [objective\|subcommand]`       | [Work toward a goal](../guide/sessions.md#goals-and-auto-continue) across turns. Opt-in.      |
| `/history`                            | Search your past prompts (also `Ctrl+R`)                                                      |
| `/copy [--role ROLE] [--headers] [N]` | [Copy the latest messages](../guide/conversation.md#copy) (also `/yank`)                      |
| `/export`                             | Export the conversation to the clipboard or a file                                            |

## Model

| Command                   | Description                                                                  |
| ------------------------- | ---------------------------------------------------------------------------- |
| `/model [provider/model]` | Pick a model, or switch to the one you name                                  |
| `/reasoning [level]`      | Pick or set how long the model thinks                                        |
| `/thinking [mode]`        | Show or fold thinking: `open`, `close`, `peek` or `toggle`                   |
| `/mode <name>`            | Switch to a [mode](permissions.md#modes)                                     |
| `/fast [on\|off\|toggle]` | Faster inference, on models that support it                                  |
| `/context`                | [What fills the context window](../guide/sessions.md#what-fills-the-context) |
| `/usage`, `/cost`         | Cost of this session and your provider's limits                              |
| `/stats`                  | Token usage over time                                                        |

## Code and projects

| Command                                   | Description                                                                                                  |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| `/diff [options] [revision] [-- path...]` | [Review changes](../guide/review.md), a branch or the history                                                |
| `/open [path[:line[:column]]]`            | [View a file](../guide/files.md#open-a-file), or pick a recent one                                           |
| `/edit [path[:line[:column]]]`            | Edit or create a file                                                                                        |
| `/files [--git] [query]`                  | [Find a file](../guide/files.md#find-a-file) by name                                                         |
| `/search [--git] [--regex] [query]`       | Search file contents                                                                                         |
| `/worktree [name] [--base ref]`           | [Pick, create or enter a worktree](../guide/parallel.md#work-in-worktrees) (also `/wt [name] [-b ref]`)      |
| `/workspace [add\|remove] [path]`         | [Switch, add or remove projects](../guide/parallel.md#work-across-projects)                                  |
| `/access [add\|read\|remove] [path]`      | Give or take back access to a directory                                                                      |
| `/cwd [path]`                             | Show or change the working directory                                                                         |
| `/ps`                                     | [Background commands](../guide/parallel.md#run-commands-in-the-background): read their output or stop them   |
| `/shell [command]`                        | [Open a shell, or run a command in one](../guide/prompts.md#run-a-shell-command-yourself) (also `:!command`) |
| `/subagents`                              | [Watch running agents](../guide/parallel.md#watch-subagents) and stop them                                   |

## Ready-made prompts

| Command                  | Description                                           |
| ------------------------ | ----------------------------------------------------- |
| `/brief [scope] [focus]` | Sum up planned or finished changes                    |
| `/handoff [focus]`       | Write a handoff for another agent                     |
| `/reflect [focus]`       | Step back and rethink recent changes                  |
| `/simplify [focus]`      | Review changed code for reuse, quality and efficiency |

## Look and notices

| Command                                  | Description                                                                   |
| ---------------------------------------- | ----------------------------------------------------------------------------- |
| `/theme [name]`                          | Try a theme for this session                                                  |
| `/color [name]`                          | Give this session a color. `/color default` clears it.                        |
| `/notify [once\|on\|off\|clear\|status]` | [Notify when a turn ends](../guide/sessions.md#get-notified-when-a-turn-ends) |
| `/nohl`                                  | Clear the search highlights                                                   |
| `/messages`                              | Recorded errors, warnings and notices                                         |

## smelt

| Command                       | Description                                                                                      |
| ----------------------------- | ------------------------------------------------------------------------------------------------ |
| `/help`                       | Show the keys (also `F1`)                                                                        |
| `/docs`                       | Open this documentation                                                                          |
| `/tip`                        | Show a tip                                                                                       |
| `/session`                    | Details of this session                                                                          |
| `/skills`                     | Loaded [skills](../customize/agent.md#skills) and where they came from                           |
| `/mcp`                        | [MCP servers](../customize/agent.md#mcp-servers), their state and tools                          |
| `/trust`                      | [Trust this project's `.smelt/`](../customize/index.md#project-config)                           |
| `/reload`                     | [Reload the config](../customize/index.md#reloading), prompt files and context limit (also `F5`) |
| `/control [on\|off]`          | Let [other programs](../guide/control.md) read and drive this session, until you quit            |
| `/version`                    | The running build                                                                                |
| `/changelog`                  | Release notes                                                                                    |
| `/upgrade [check\|status]`    | [Update smelt](cli.md#smelt-upgrade), only check, or show the progress                           |
| `/restart [now\|all\|cancel]` | [Restart](cli.md#restart) into the installed version once idle, and resume                       |
| `/detach`                     | [Leave the session running](../guide/sessions.md#keep-a-session-running) in the background       |
| `/exit`, `/quit`              | Quit (also `:q`, `:qa`, `:wq`, `:wqa`). Asks again over a running command or a stashed prompt.   |
