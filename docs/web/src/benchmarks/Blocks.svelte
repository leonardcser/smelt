<script lang="ts">
  // Each agent's memory after 64 turns, as a square drawn to scale.
  import { agents, color, memory } from "./agents";
  import Flame from "./Flame.svelte";

  const heaviest = memory.results.toReversed();
  const units = heaviest.reduce((sum, r) => sum + Math.sqrt(r.value), 0);
</script>

<figure>
  <ul style="--units: {units}">
    {#each heaviest as r (r.id)}
      <li class={{ me: r.id === "smelt" }} style="--side: {Math.sqrt(r.value)}; --tint: {color(r.id)}">
        <div class="block" aria-hidden="true">
          {#if r.id === "smelt"}<Flame />{:else}<span class="icon">{@html agents[r.id].icon}</span>{/if}
        </div>
        <p>{agents[r.id].name} <span class="quiet">{r.value} MiB</span></p>
      </li>
    {/each}
  </ul>
  <figcaption class="quiet">Memory after the same 64 turns, drawn to scale</figcaption>
</figure>

<style>
  figure {
    margin: 0;
  }
  ul {
    --space: 0.75rem;
    container-type: inline-size;
    display: flex;
    align-items: flex-end;
    gap: var(--space);
  }
  li {
    --unit: calc((100cqw - 6 * var(--space)) / var(--units));
    width: calc(var(--side) * var(--unit));
  }
  .block {
    display: grid;
    place-items: center;
    aspect-ratio: 1;
    background: color-mix(in srgb, var(--tint) 18%, var(--paper));
  }
  .icon {
    width: 28%;
    height: 28%;
  }
  p {
    display: flex;
    flex-direction: column;
    padding-top: 0.6rem;
    font-size: 0.95rem;
    line-height: 1.35;
    white-space: nowrap;
  }
  .me {
    font-weight: 600;
  }
  figcaption {
    margin-top: 1.25rem;
  }
  @media (max-width: 60rem) {
    ul {
      flex-wrap: wrap;
      row-gap: 1rem;
    }
    li {
      --unit: calc((100cqw - 3 * var(--space)) / 88);
      min-width: 5.75rem;
    }
    .block {
      width: calc(var(--side) * var(--unit));
    }
  }
</style>
