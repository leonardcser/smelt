---
title: "Benchmarks vs Claude Code, Codex and opencode"
description:
  "Startup time, memory, CPU and install size of smelt, pi, codex, claude code,
  opencode, omp and fx on the same scripted coding work."
template: benchmarks.html
---

# Benchmarks

smelt and six other coding agents on the same scripted work, measured from
2026-12-11 to 2026-12-13. Lower is better.

<div class="bench" markdown>

<div markdown>
<p class="eyebrow">Startup</p>
<p class="stat">24<small>ms</small></p>
<ol class="chart" aria-label="startup time, lower is better" markdown>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:2.0%;--lo:1.9%;--hi:4.3%"></i><b>5 ms</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:8.3%;--lo:7.9%;--hi:8.3%"></i><b>22 ms</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:8.9%;--lo:8.6%;--hi:9.1%"></i><b>24 ms</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:35.6%;--lo:33.9%;--hi:39.1%"></i><b>95 ms</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:49.5%;--lo:47.0%;--hi:52.9%"></i><b>132 ms</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:93.5%;--lo:92.0%;--hi:100.0%"></i><b>249 ms</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:100.0%;--lo:98.4%;--hi:100.0%"></i><b>266 ms</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">Memory at start</p>
<p class="stat">22<small>MiB</small></p>
<ol class="chart" aria-label="memory at start, lower is better" markdown>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:1.1%;--lo:1.1%;--hi:1.1%"></i><b>5 MiB</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:4.8%;--lo:4.7%;--hi:4.8%"></i><b>22 MiB</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:25.3%;--lo:22.8%;--hi:25.5%"></i><b>117 MiB</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:25.9%;--lo:25.8%;--hi:25.9%"></i><b>120 MiB</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:26.3%;--lo:26.2%;--hi:26.5%"></i><b>122 MiB</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:63.2%;--lo:59.4%;--hi:65.3%"></i><b>292 MiB</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:97.9%;--lo:94.3%;--hi:100.0%"></i><b>453 MiB</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">CPU in 5 idle minutes</p>
<p class="stat">0.6<small>ms</small></p>
<ol class="chart" aria-label="CPU in 5 idle minutes, lower is better" markdown>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:0.0%;--lo:0.0%;--hi:0.0%"></i><b>0.6 ms</b></li>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:2.5%;--lo:2.5%;--hi:2.5%"></i><b>41 ms</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:3.0%;--lo:3.0%;--hi:3.1%"></i><b>49 ms</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:5.9%;--lo:5.5%;--hi:5.9%"></i><b>96 ms</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:8.7%;--lo:8.4%;--hi:9.0%"></i><b>141 ms</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:59.3%;--lo:58.4%;--hi:62.1%"></i><b>960 ms</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:99.1%;--lo:97.5%;--hi:100.0%"></i><b>1.6 s</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">Memory after 64 turns</p>
<p class="stat">93<small>MiB</small></p>
<ol class="chart" aria-label="memory after 64 turns, lower is better" markdown>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:13.4%;--lo:13.3%;--hi:14.0%"></i><b>93 MiB</b></li>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:26.4%;--lo:21.1%;--hi:30.7%"></i><b>183 MiB</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:27.2%;--lo:26.6%;--hi:28.5%"></i><b>188 MiB</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:29.9%;--lo:29.6%;--hi:30.1%"></i><b>207 MiB</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:56.2%;--lo:56.1%;--hi:56.6%"></i><b>389 MiB</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:96.2%;--lo:95.7%;--hi:98.7%"></i><b>665 MiB</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:98.8%;--lo:98.0%;--hi:100.0%"></i><b>683 MiB</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">CPU on a task with 24 tool calls</p>
<p class="stat">5.5<small>s</small></p>
<ol class="chart" aria-label="cpu on a task with 24 tool calls, lower is better" markdown>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:18.6%;--lo:18.3%;--hi:18.6%"></i><b>1.6 s</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:36.6%;--lo:36.4%;--hi:36.6%"></i><b>3.2 s</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:37.8%;--lo:37.6%;--hi:37.8%"></i><b>3.3 s</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:54.8%;--lo:54.6%;--hi:55.2%"></i><b>4.8 s</b></li>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:57.6%;--lo:57.4%;--hi:58.1%"></i><b>5.0 s</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:62.8%;--lo:62.4%;--hi:63.2%"></i><b>5.5 s</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:98.8%;--lo:98.8%;--hi:100.0%"></i><b>8.6 s</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">Install size</p>
<p class="stat">44<small>MiB</small></p>
<ol class="chart" aria-label="install size, lower is better" markdown>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:2.2%;--lo:2.2%;--hi:2.2%"></i><b>10 MiB</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:9.3%;--lo:9.3%;--hi:9.3%"></i><b>44 MiB</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:55.1%;--lo:55.1%;--hi:55.1%"></i><b>262 MiB</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:60.4%;--lo:60.4%;--hi:60.4%"></i><b>287 MiB</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:65.2%;--lo:65.2%;--hi:65.2%"></i><b>309 MiB</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:84.1%;--lo:84.1%;--hi:84.1%"></i><b>399 MiB</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:100.0%;--lo:100.0%;--hi:100.0%"></i><b>474 MiB</b></li>
</ol>
</div>

</div>

The bar is the median of 3 runs, the line spans all three.

## Method

A scripted model gives every agent the same work and checks each tool result.
The agents run for real, each alone in a container with 2 CPUs and 4 GiB, and
the host measures the container from outside. All runs use one Linux host.

Versions: smelt `0.10.0`, pi `1.9.1`, codex `0.177.1`, claude code `2.1.341`, opencode `2.5.1`, omp `19.5.0`, fx `0.0.20`.

Session disk use, CPU by streaming speed, the full method and the code to rerun
it are on [harness-lab](https://leonardcser.github.io/harness-lab/resources/).
