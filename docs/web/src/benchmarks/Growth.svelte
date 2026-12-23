<script lang="ts">
  // Memory over one long session, a line for each agent. Point at the chart to
  // read a turn.
  import Agent from "./Agent.svelte";
  import { agents, color, growth, turns, type Id } from "./agents";

  const MOST = 700; // MiB
  const GAP = 8.5; // between two names, in hundredths of the height
  const LAST = turns.length - 1;
  const x = (turn: number) => ((turn - 1) / 63) * 100;
  const y = (mib: number) => 100 - (mib / MOST) * 100;

  // Names sit at the end of their line, moved up where they would touch. On a
  // small screen they are a legend under the plot.
  let below = 104 + GAP;
  const lines = (Object.entries(growth) as [Id, number[]][]).map(([id, values]) => {
    const end = y(values[LAST]);
    below = Math.min(end, below - GAP);
    return { id, values, end, at: below };
  });

  let read = $state(LAST);
  function onpointermove(e: PointerEvent & { currentTarget: HTMLElement }) {
    const box = e.currentTarget.getBoundingClientRect();
    const near = ((e.clientX - box.left) / box.width) * 100;
    read = turns.reduce((best, turn, i) => (Math.abs(x(turn) - near) < Math.abs(x(turns[best]) - near) ? i : best), 0);
  }
</script>

<figure>
  <figcaption>Memory over a long session<span class="quiet">Turn {turns[read]}</span></figcaption>
  <div class="chart" aria-hidden="true">
    <div class="scale quiet">
      {#each [0, 200, 400, 600] as mib (mib)}<span style:top="{y(mib)}%">{mib}{mib === 600 ? " MiB" : ""}</span>{/each}
    </div>
    <div class="plot" role="presentation" {onpointermove} onpointerleave={() => (read = LAST)}>
      {#each [0, 200, 400, 600] as mib (mib)}<i class="rule" style:top="{y(mib)}%"></i>{/each}
      <i class="read" style:left="{x(turns[read])}%"></i>
      <svg viewBox="0 0 100 100" preserveAspectRatio="none">
        {#each lines.toReversed() as l (l.id)}
          <polyline
            class={{ me: l.id === "smelt" }}
            stroke={color(l.id)}
            points={l.values.map((mib, i) => `${x(turns[i])},${y(mib)}`).join(" ")}
          />
        {/each}
      </svg>
      {#each lines.toReversed() as l (l.id)}
        {#each l.values as mib, i (i)}
          <i class="point" style:left="{x(turns[i])}%" style:top="{y(mib)}%" style:background={color(l.id)}></i>
        {/each}
      {/each}
    </div>
    <svg class="leads" viewBox="0 0 100 100" preserveAspectRatio="none">
      {#each lines as l (l.id)}<path d="M25 {l.end}L90 {l.at}" stroke={color(l.id)} />{/each}
    </svg>
    <ul>
      {#each lines as l (l.id)}
        <li class={{ me: l.id === "smelt" }} style:top="{l.at}%">
          <i class="key" style:background={color(l.id)}></i><Agent id={l.id} /> <span>{l.values[read]} MiB</span>
        </li>
      {/each}
    </ul>
    <p class="turns quiet">
      {#each turns.filter((t) => t !== 4) as t (t)}<span style:left="{x(t)}%">{t === 1 ? "Turn 1" : t}</span>{/each}
    </p>
  </div>
  <div class="visually-hidden">
    <table>
      <caption>Memory in MiB by turn</caption>
      <thead>
        <tr>
          <th scope="col">Agent</th>{#each turns as t (t)}<th scope="col">Turn {t}</th>{/each}
        </tr>
      </thead>
      <tbody>
        {#each lines as l (l.id)}
          <tr>
            <th scope="row">{agents[l.id].name}</th>{#each l.values as mib, i (i)}<td>{mib}</td>{/each}
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
</figure>

<style>
  figure {
    position: relative;
    margin: 0;
    font-size: 0.9rem;
  }
  figcaption {
    display: flex;
    justify-content: space-between;
    margin-bottom: 2rem;
    font-weight: 600;
  }
  figcaption span {
    font-weight: 400;
    font-variant-numeric: tabular-nums;
  }
  .chart {
    display: grid;
    grid-template-columns: 3.75em minmax(0, 1fr) 1.75rem 12em;
    grid-template-rows: 20rem 1.75rem;
  }
  .scale,
  .plot,
  ul,
  .turns {
    position: relative;
  }
  .scale,
  .turns {
    font-size: 0.85em;
  }
  .scale span,
  .turns span {
    position: absolute;
    translate: 0 -50%;
    white-space: nowrap;
  }
  .turns {
    grid-column: 2;
  }
  .turns span {
    top: 0.5rem;
    translate: -50% 0;
  }
  .turns span:first-child {
    translate: 0 0;
  }
  .plot {
    touch-action: pan-y;
  }
  .plot > i {
    position: absolute;
  }
  .rule {
    inset-inline: 0;
    border-top: 1px solid var(--rule);
  }
  .read {
    inset-block: 0;
    border-left: 1px dashed var(--mark);
  }
  .point {
    width: 7px;
    height: 7px;
    translate: -50% -50%;
    outline: 1.5px solid var(--paper);
  }
  svg {
    position: absolute;
    width: 100%;
    height: 100%;
    overflow: visible;
  }
  .leads {
    position: static;
  }
  .key {
    display: none;
  }
  polyline,
  path {
    fill: none;
    stroke-width: 2;
    vector-effect: non-scaling-stroke;
  }
  polyline.me {
    stroke-width: 3;
  }
  path {
    stroke-width: 1;
    opacity: 0.6;
  }
  li {
    position: absolute;
    inset-inline: 0;
    display: flex;
    justify-content: space-between;
    translate: 0 -50%;
    line-height: 1.2;
    white-space: nowrap;
  }
  li > span {
    color: var(--quiet);
    font-variant-numeric: tabular-nums;
  }
  .me,
  .me > span {
    font-weight: 600;
    color: var(--ink);
  }
  @media (max-width: 40rem) {
    figcaption {
      margin-bottom: 1rem;
    }
    .chart {
      grid-template-columns: 3.75em minmax(0, 1fr) 0.5em;
      grid-template-rows: 20rem 1.75rem auto;
    }
    .leads {
      display: none;
    }
    .turns {
      grid-row: 2;
    }
    ul {
      grid-row: 3;
      grid-column: 1 / -1;
      margin-top: 1rem;
      columns: 10.5em 2;
      column-gap: 1.5rem;
    }
    li {
      position: static;
      align-items: center;
      translate: none;
      break-inside: avoid;
      padding-block: 0.3rem;
    }
    li > span:last-child {
      margin-left: auto;
    }
    .key {
      display: block;
      width: 0.7em;
      height: 0.7em;
      margin-right: 0.6em;
    }
    li :global(.icon) {
      display: none;
    }
  }
</style>
