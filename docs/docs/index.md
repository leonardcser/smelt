---
template: home.html
title: "A fast, open-source, Lua-scriptable coding agent for the terminal"
description: "smelt is an open-source terminal coding agent with a Rust core and Lua plugins, vim keys everywhere and over thirty themes. Install it in one command."
---

<div class="row cells pillars" markdown>

<div markdown>

### :lucide-square-terminal: Works in your terminal

It reads your code, edits files and runs commands to finish a task, and
asks before anything risky.

</div>

<div markdown>

### :lucide-cpu: Runs on any model

Your ChatGPT, Copilot, Claude Code or Antigravity plan, any API, or a
model on your own machine.

</div>

<div markdown>

### :lucide-puzzle: Changes with Lua

Commands, tools, keys and the whole interface are Lua files that reload
while it runs.

</div>

</div>

<div class="row head" markdown>

## Fast and light

One Rust binary, measured against six other terminal agents on the same
scripted work.

</div>

<div class="row cells stats" markdown>

<div markdown>
<p class="eyebrow">Startup</p>
<p class="stat">34<small>ms</small></p>
<ol class="chart" aria-label="startup time, lower is better" markdown>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:1.6%;--lo:1.6%;--hi:1.7%"></i><b>5 ms</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:11.5%;--lo:11.3%;--hi:12.7%"></i><b>34 ms</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:11.7%;--lo:10.4%;--hi:12.3%"></i><b>35 ms</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:50.9%;--lo:46.5%;--hi:53.6%"></i><b>151 ms</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:87.4%;--lo:84.9%;--hi:88.2%"></i><b>260 ms</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:91.1%;--lo:90.4%;--hi:92.0%"></i><b>271 ms</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:96.5%;--lo:93.0%;--hi:100.0%"></i><b>287 ms</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">CPU in 5 idle minutes</p>
<p class="stat">0.6<small>ms</small></p>
<ol class="chart" aria-label="CPU in 5 idle minutes, lower is better" markdown>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:0.0%;--lo:0.0%;--hi:0.0%"></i><b>0.6 ms</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:3.4%;--lo:3.2%;--hi:3.5%"></i><b>53 ms</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:5.9%;--lo:5.8%;--hi:6.0%"></i><b>93 ms</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:33.0%;--lo:32.9%;--hi:34.4%"></i><b>515 ms</b></li>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:58.6%;--lo:58.1%;--hi:58.8%"></i><b>913 ms</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:65.7%;--lo:64.0%;--hi:77.9%"></i><b>1.0 s</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:98.5%;--lo:97.6%;--hi:100.0%"></i><b>1.5 s</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">Memory after 64 turns</p>
<p class="stat">104<small>MiB</small></p>
<ol class="chart" aria-label="memory after 64 turns, lower is better" markdown>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:13.5%;--lo:13.4%;--hi:13.7%"></i><b>104 MiB</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:25.3%;--lo:24.3%;--hi:25.8%"></i><b>194 MiB</b></li>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:30.7%;--lo:24.0%;--hi:31.2%"></i><b>236 MiB</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:50.3%;--lo:50.2%;--hi:51.5%"></i><b>387 MiB</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:60.7%;--lo:58.8%;--hi:63.3%"></i><b>466 MiB</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:78.1%;--lo:75.5%;--hi:80.4%"></i><b>600 MiB</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:94.6%;--lo:94.2%;--hi:100.0%"></i><b>727 MiB</b></li>
</ol>
</div>

</div>

<div class="row more" markdown>

Lower is better. The bar is the median of 3 runs on the same scripted coding
work, the line spans all three.
[Install size, CPU on a task and the method](guide/benchmarks.md){ .cta }

</div>


<div class="row head" markdown>

## What smelt does best

What you get here and rarely anywhere else.

</div>

<div class="row story" markdown>

<div markdown>

### Change anything, live

Keymaps, commands, tools and the whole interface are Lua files. Save one
and smelt reloads it, with no build step. This one adds `/hello`:

```lua
smelt.cmd.register("hello", function(arg)
  local name = (arg and arg ~= "") and arg or "world"
  smelt.notify.info("hello, " .. name)
end, { desc = "greet someone" })
```

[Write a plugin](extend/index.md){ .cta }

</div>

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="assets/replays/plugin.json" aria-label="The /hello command from a plugin, completed and run" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

</div>

<div class="row story story--flip" markdown>

<div markdown>

### Math and images, inline

Equations, plots and images render in place in terminals with Kitty
graphics, like Ghostty and kitty. Other terminals get plain text.

[Images and math](guide/prompts.md#images-math-and-diagrams){ .cta }

</div>

<figure class="term term--keys" style="--cols: 80; --rows: 24" data-replay="assets/replays/graphics.json" aria-label="An answer with the gradient descent and Adam update equations rendered as images, then the agent showing a plot inline" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

</div>

<div class="row story" markdown>

<div markdown>

### Your hands stay on the keys

The same motions work in the prompt and the transcript. Jump, search and
yank agent output, then paste it back, without the mouse.

[Keybindings](reference/keybindings.md){ .cta }

</div>

<figure class="term term--keys" style="--cols: 110; --rows: 28" data-replay="assets/replays/vim.json" aria-label="Editing a prompt with vim motions, yanking a word from the transcript and pasting it back" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

</div>

<div class="row head" markdown>

## Works with

Use the subscription you already pay for, or any API.

</div>

<div class="row cells compat" markdown>

<div markdown>

Subscriptions

- :fontawesome-brands-openai: ChatGPT
- :simple-githubcopilot: GitHub Copilot
- :simple-claude:{ .claude } Claude Code
- :brand-antigravity: Antigravity
- :brand-kimi: Kimi Code

Systems

- :simple-linux: Linux
- :simple-apple: macOS
- :brand-windows:{ .windows } Windows

</div>

<div markdown>

APIs and local models

- :fontawesome-brands-openai: OpenAI
- :simple-anthropic: Anthropic
- :brand-gemini: Gemini
- :brand-openrouter: OpenRouter
- :simple-ollama: Ollama
- :brand-vllm: vLLM
- :brand-llamacpp: llama.cpp

</div>

<div markdown>

Terminal graphics

- :brand-ghostty: Ghostty
- :brand-kitty: kitty
- :brand-tmux: tmux

Tools

- :simple-modelcontextprotocol: MCP servers
- :lucide-bot: ACP agents
- ![](assets/integrations/herdr.svg) herdr
- ![](assets/integrations/rex.webp) Rex

</div>

</div>

<div class="row row--close head" markdown>

## Make it yours

One small binary, your model, your keys and your Lua. Open source under the
[MIT license](https://github.com/leonardcser/smelt/blob/main/LICENSE), in
beta until 1.0.

<p class="home__end" markdown>
[Get started](guide/getting-started.md){ .md-button .md-button--primary }
[Plugin gallery](gallery/index.md){ .md-button }
[GitHub](https://github.com/leonardcser/smelt){ .md-button }
</p>

</div>
