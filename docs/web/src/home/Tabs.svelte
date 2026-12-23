<script lang="ts" generics="T extends { id: string; name: string }">
  // Tabs for panels with the ids `<prefix>-<tab>`. Each page's look.css picks how they look.
  import type { Snippet } from "svelte";

  interface Props {
    tabs: T[];
    selected: string;
    label: string;
    prefix: string;
    icon?: Snippet<[T]>;
  }
  let { tabs, selected = $bindable(), label, prefix, icon }: Props = $props();
  let list: HTMLElement;

  function onkeydown(e: KeyboardEvent) {
    const at = tabs.findIndex((tab) => tab.id === selected);
    const to = { ArrowRight: at + 1, ArrowLeft: at - 1, Home: 0, End: -1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    selected = tabs.at(to % tabs.length)!.id;
    (list.children[tabs.findIndex((tab) => tab.id === selected)] as HTMLElement).focus();
  }
</script>

<div class="tabs" role="tablist" aria-label={label} bind:this={list}>
  {#each tabs as tab (tab.id)}
    <button
      type="button"
      role="tab"
      id="{prefix}-tab-{tab.id}"
      aria-controls="{prefix}-{tab.id}"
      aria-selected={tab.id === selected}
      tabindex={tab.id === selected ? 0 : -1}
      onclick={() => (selected = tab.id)}
      {onkeydown}
    >
      {@render icon?.(tab)}{tab.name}
    </button>
  {/each}
</div>
