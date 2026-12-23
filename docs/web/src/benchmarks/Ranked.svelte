<script lang="ts">
  // Agents ranked by one measure: a bar for the median, a capped line for the range.
  import Agent from "./Agent.svelte";
  import { color, format, type Measure } from "./agents";

  let { measure }: { measure: Measure } = $props();
  const most = $derived(Math.max(...measure.results.map((r) => r.hi ?? r.value)));
  const at = (value: number) => `${(value / most) * 100}%`;
</script>

<ol aria-label="{measure.title}, lower is better">
  {#each measure.results as r (r.id)}
    <li class={{ me: r.id === "smelt" }} style:--bar={color(r.id)}>
      <Agent id={r.id} />
      <span class="track" aria-hidden="true">
        <i class="bar" style:width={at(r.value)}></i>
        {#if r.lo !== undefined && r.hi !== undefined}
          <i class="range" style:left={at(r.lo)} style:width={at(r.hi - r.lo)}></i>
        {/if}
      </span>
      <b>{format(r.value, measure.unit)}</b>
    </li>
  {/each}
</ol>

<style>
  li {
    display: grid;
    grid-template-columns: 7.75em minmax(0, 1fr) 4.5em;
    align-items: center;
    gap: 0.75em;
    height: var(--row, 1.9em);
    font-size: var(--plot, 0.95rem);
    color: var(--quiet);
  }
  .me {
    font-weight: 600;
    color: var(--ink);
  }
  .track {
    position: relative;
    display: flex;
    align-items: center;
    height: 100%;
  }
  .bar {
    min-width: 2px;
    height: var(--bar-height, 0.7em);
    background: color-mix(in srgb, var(--bar) 45%, var(--paper));
    transition: width 0.25s;
  }
  .me .bar {
    background: var(--bar);
  }
  .range {
    position: absolute;
    height: 0.5em;
    border-inline: 1px solid var(--ink);
    background: linear-gradient(var(--ink), var(--ink)) center / 100% 1px no-repeat;
    opacity: 0.6;
  }
  b {
    font-weight: inherit;
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
</style>
