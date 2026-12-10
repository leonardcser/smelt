---
title: "Benchmarks vs Claude Code, Codex and opencode"
description:
  "Startup time, memory, CPU and install size of smelt, pi, codex, claude code,
  opencode, omp and fx on the same scripted coding work."
template: benchmarks.html
---

# Benchmarks

smelt and six other coding agents on the same scripted work, measured on
2026-11-27. Lower is better.

<div class="bench" markdown>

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
<p class="eyebrow">Memory at start</p>
<p class="stat">20<small>MiB</small></p>
<ol class="chart" aria-label="memory at start, lower is better" markdown>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:1.3%;--lo:1.3%;--hi:1.3%"></i><b>4 MiB</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:5.8%;--lo:5.6%;--hi:5.8%"></i><b>20 MiB</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:30.6%;--lo:30.5%;--hi:30.7%"></i><b>103 MiB</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:36.7%;--lo:36.3%;--hi:37.1%"></i><b>124 MiB</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:55.4%;--lo:55.3%;--hi:55.5%"></i><b>187 MiB</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:68.6%;--lo:68.1%;--hi:69.4%"></i><b>232 MiB</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:98.0%;--lo:97.2%;--hi:100.0%"></i><b>331 MiB</b></li>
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

<div markdown>
<p class="eyebrow">CPU on a task with 24 tool calls</p>
<p class="stat">6.2<small>s</small></p>
<ol class="chart" aria-label="cpu on a task with 24 tool calls, lower is better" markdown>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:43.1%;--lo:43.1%;--hi:43.3%"></i><b>3.2 s</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:50.9%;--lo:50.7%;--hi:51.3%"></i><b>3.8 s</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:57.4%;--lo:57.4%;--hi:57.5%"></i><b>4.3 s</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:67.1%;--lo:66.5%;--hi:67.4%"></i><b>5.0 s</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:82.8%;--lo:82.7%;--hi:82.8%"></i><b>6.2 s</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:90.0%;--lo:88.8%;--hi:91.6%"></i><b>6.7 s</b></li>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:99.5%;--lo:99.4%;--hi:100.0%"></i><b>7.5 s</b></li>
</ol>
</div>

<div markdown>
<p class="eyebrow">Install size</p>
<p class="stat">45<small>MiB</small></p>
<ol class="chart" aria-label="install size, lower is better" markdown>
<li class="fx" markdown="span"><span class="agent">:agent-fx:fx</span><i style="--v:1.8%;--lo:1.8%;--hi:1.8%"></i><b>9 MiB</b></li>
<li class="smelt me" markdown="span"><span class="agent">:agent-smelt:smelt</span><i style="--v:9.0%;--lo:9.0%;--hi:9.0%"></i><b>45 MiB</b></li>
<li class="opencode" markdown="span"><span class="agent">:agent-opencode:opencode</span><i style="--v:52.1%;--lo:52.1%;--hi:52.1%"></i><b>262 MiB</b></li>
<li class="omp" markdown="span"><span class="agent">:agent-omp:omp</span><i style="--v:58.5%;--lo:58.5%;--hi:58.5%"></i><b>294 MiB</b></li>
<li class="claude-code" markdown="span"><span class="agent">:agent-claude-code:claude code</span><i style="--v:76.2%;--lo:76.2%;--hi:76.2%"></i><b>384 MiB</b></li>
<li class="pi" markdown="span"><span class="agent">:agent-pi:pi</span><i style="--v:78.9%;--lo:78.9%;--hi:78.9%"></i><b>397 MiB</b></li>
<li class="codex" markdown="span"><span class="agent">:agent-codex:codex</span><i style="--v:100.0%;--lo:100.0%;--hi:100.0%"></i><b>503 MiB</b></li>
</ol>
</div>

</div>

The bar is the median of 3 runs, the line spans all three.

## Method

A scripted model gives every agent the same work and checks each tool result.
The agents run for real, each alone in a container with 2 CPUs and 4 GiB, and
the host measures the container from outside. All runs use one Linux host.

Versions: smelt `0.8.1`, pi `1.6.1`, codex `0.172.0`, claude code `2.1.332`, opencode `2.4.1`, omp `19.2.1`, fx `0.0.18`.

Session disk use, CPU by streaming speed, the full method and the code to rerun
it are on [harness-lab](https://leonardcser.github.io/harness-lab/resources/).
