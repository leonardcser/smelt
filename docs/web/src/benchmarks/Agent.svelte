<script lang="ts">
  // An agent's mark and name.
  import { agents, type Id } from "./agents";

  let { id }: { id: Id } = $props();
</script>

<span class="agent"><span class="icon" aria-hidden="true">{@html agents[id].icon}</span>{agents[id].name}</span>

<style>
  .agent {
    display: inline-flex;
    align-items: center;
    gap: 0.5em;
    white-space: nowrap;
  }
  .icon {
    color: var(--ink);
  }
</style>
