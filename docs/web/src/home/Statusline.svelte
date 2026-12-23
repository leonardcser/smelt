<script lang="ts">
  // The page's statusline. It looks like smelt's and says where you are on the page.
  import { copy } from "../scripts/clipboard";
  import { bar } from "./bar.svelte";
  import { command } from "./install.svelte";
  import * as scroll from "./scroll";

  const LINE = 26; // px of page per line, for the cursor
  const NOTICE = 2500; // ms
  const ICONS: Record<string, string> = { read: "○", write: "→", plan: "◇" };
  const KEYS = [
    ["j/k", "scroll"],
    ["G", "end"],
    ["y", "copy install command"],
  ];

  let here = $state({ slug: "hello", mode: "read" });
  let line = $state(1);
  let read = $state(0);
  let selecting = $state(false);
  let pending = $state("");
  let frame = 0;

  function look() {
    frame = 0;
    const end = document.documentElement.scrollHeight - innerHeight;
    const section = [...document.querySelectorAll<HTMLElement>("[data-slug]")].findLast(
      (part) => scrollY >= end - 1 || part.getBoundingClientRect().top < innerHeight / 2,
    );
    if (section) here = { slug: section.dataset.slug!, mode: section.dataset.mode! };
    line = Math.round(scrollY / LINE) + 1;
    read = end > 0 ? Math.round(Math.min(Math.max(scrollY / end, 0), 1) * 100) : 100;
  }
  const follow = () => (frame ||= requestAnimationFrame(look));

  $effect(() => {
    follow();
    return () => cancelAnimationFrame(frame);
  });
  $effect(() => {
    if (!bar.notice) return;
    const done = setTimeout(() => (bar.notice = null), NOTICE);
    return () => clearTimeout(done);
  });

  async function onkeydown(e: KeyboardEvent) {
    if (!bar.keys || e.ctrlKey || e.metaKey || e.altKey) return;
    if ((e.target as Element).closest("input:not([type=checkbox]), textarea, select, dialog")) return;
    const chord = pending + e.key;
    pending = "";
    if (chord === "j" || chord === "k") {
      const direction = chord === "j" ? 1 : -1;
      if (e.repeat) scroll.hold(direction);
      else scroll.step(direction);
    } else if (chord === "gg") scroll.toStart();
    else if (chord === "G") scroll.toEnd();
    else if (chord === "y") {
      if (!selecting && (await copy(command()))) bar.notice = { text: "install command copied" };
    } else if (chord === "g") pending = "g";
  }
</script>

<svelte:window
  onscroll={follow}
  onresize={follow}
  onblur={scroll.release}
  onwheel={scroll.stop}
  onpointerdown={scroll.stop}
  {onkeydown}
  onkeyup={scroll.release}
/>
<svelte:document onselectionchange={() => (selecting = getSelection()?.isCollapsed === false)} />

<div class="bar" aria-hidden="true">
  <span class="slug">{` ${here.slug} `}</span>
  <span class={selecting ? "visual" : "normal"}>{selecting ? " VISUAL " : " NORMAL "}</span>
  <span class={here.mode}>{` ${ICONS[here.mode]} ${here.mode} `}</span>
  <span class="gap"></span>
  {#if bar.notice}
    <span class="notice">{`${bar.notice.text}  `}</span>
  {:else if bar.keys && line === 1}
    {#each KEYS as [key, does] (key)}
      <span class="key"><b>{key}</b>{` ${does}  `}</span>
    {/each}
  {/if}
  <span>{`${pending}${line}:1 ${read}% `}</span>
</div>
<p class="visually-hidden" role="status">{bar.notice?.text}</p>

<style>
  .bar {
    position: fixed;
    z-index: 3;
    inset: auto 0 0;
    display: flex;
    overflow: hidden;
    font-family: var(--mono);
    font-size: 15px;
    line-height: 20px;
    font-variant-ligatures: none;
    white-space: pre;
    color: var(--quiet);
    background: light-dark(#dadada, #121212);
  }
  /* The end of the page stays above the bar. */
  :global(body) {
    padding-bottom: 20px;
  }
  span {
    flex: none;
  }
  /* smelt's colors, some a little darker where they sit on light grounds. */
  .slug {
    color: #000000;
    background: #ff8700;
  }
  .normal,
  .visual {
    background: light-dark(#e4e4e4, #303030);
  }
  .normal {
    color: light-dark(#1f5f87, #5fafd7);
  }
  .visual {
    color: light-dark(#8a2f8a, #d787d7);
  }
  .read,
  .write,
  .plan {
    background: light-dark(#eeeeee, #1c1c1c);
  }
  .read {
    color: light-dark(#585858, #9e9e9e);
  }
  .write {
    color: light-dark(#6a3fbf, #af87ff);
  }
  .plan {
    color: light-dark(#0f6b55, #5fd7af);
  }
  .gap {
    flex: 1;
  }
  .notice,
  b {
    color: var(--ink);
  }
  @media (max-width: 25rem) {
    .normal {
      display: none;
    }
  }
  @media (hover: none), (max-width: 60rem) {
    .key {
      display: none;
    }
  }
</style>
