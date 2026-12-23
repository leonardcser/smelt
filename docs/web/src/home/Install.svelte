<script lang="ts">
  import { Check, Copy, Download, Eye, Package, SquareTerminal } from "@lucide/svelte";
  import { bar } from "./bar.svelte";
  import { copy } from "../scripts/clipboard";
  import { links } from "../site";
  import { methods } from "./copy";
  import { command, install } from "./install.svelte";
  import Tabs from "./Tabs.svelte";

  const icons = { shell: SquareTerminal, cargo: Package, binary: Download };
  const tabs = methods.map((m) => ({ ...m, Icon: icons[m.id as keyof typeof icons] }));
  let copied = $state(false);

  async function onclick() {
    copied = await copy(command());
    if (copied) bar.notice = { text: "install command copied" };
    setTimeout(() => (copied = false), 1600);
  }
</script>

<div class="install">
  <Tabs {tabs} bind:selected={install.method} label="Ways to install" prefix="install">
    {#snippet icon(tab)}<tab.Icon size={16} aria-hidden="true" />{/snippet}
  </Tabs>
  <!-- They share one cell, so the box keeps its height whichever shows. -->
  <div class="panels">
    {#each methods as m (m.id)}
      <div
        class="panel"
        id="install-{m.id}"
        role="tabpanel"
        aria-labelledby="install-tab-{m.id}"
        hidden={m.id !== install.method}
      >
        {#if m.command}
          <code>{m.command}</code>
          {#if m.script}
            <a class="action view" href={m.script} aria-label="View the install script" data-tip="View script">
              <Eye size={18} aria-hidden="true" />
            </a>
          {/if}
          <button
            class="action"
            type="button"
            {onclick}
            aria-label="Copy the install command"
            data-tip={copied ? "Copied" : "Copy"}
          >
            {#if copied}<Check size={18} aria-hidden="true" />{:else}<Copy size={18} aria-hidden="true" />{/if}
          </button>
        {:else}
          <p>{m.text}</p>
          <a class="button" href={links.releases}>Download</a>
        {/if}
      </div>
    {/each}
  </div>
</div>

<style>
  .install {
    width: 100%;
    max-width: var(--install-width, 47rem);
    text-align: left;
  }
  .panels {
    display: grid;
    background: var(--field);
  }
  .panel {
    display: flex;
    grid-area: 1 / 1;
    align-items: center;
    min-width: 0;
    min-height: 3.5rem;
  }
  .panel[hidden] {
    visibility: hidden;
  }
  code,
  p {
    flex: 1;
    min-width: 0;
    padding: 0.75rem 0 0.75rem 1rem;
  }
  code {
    overflow-wrap: anywhere;
    font-size: 0.85rem;
    line-height: 1.5;
  }
  .action {
    position: relative;
    display: grid;
    flex: none;
    place-items: center;
    width: 2.25rem;
    height: 3.25rem;
    border: 0;
    color: var(--accent);
    background: none;
  }
  .view {
    color: var(--quiet);
  }
  .action:last-child {
    margin-inline-end: 0.375rem;
  }
  .action:hover {
    color: var(--ink);
  }
  .action::after {
    position: absolute;
    bottom: calc(100% - 0.4rem);
    left: 50%;
    padding: 0.25rem 0.5rem;
    font: 400 0.8rem / 1.2 var(--text);
    white-space: nowrap;
    color: var(--paper);
    background: var(--ink);
    content: attr(data-tip);
    translate: -50%;
    visibility: hidden;
    pointer-events: none;
  }
  .action:focus-visible::after {
    visibility: visible;
  }
  @media (hover: hover) {
    .action:hover::after {
      visibility: visible;
    }
  }
  .button {
    margin-inline-end: 0.5rem;
  }
  @media (max-width: 40rem) {
    code {
      padding-inline-start: 0.75rem;
      font-size: 0.75rem;
    }
    .action:last-child {
      margin-inline-end: 0;
    }
  }
  @media (max-width: 22rem) {
    code {
      padding-inline-start: 0.5rem;
      font-size: 0.7rem;
    }
  }
</style>
