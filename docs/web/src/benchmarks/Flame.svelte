<script lang="ts">
  // A block made of the logo's flame. It fills the box it is in.
  import { pixels, SIDE } from "./flame";
</script>

<svg viewBox="0 0 {SIDE} {SIDE}" preserveAspectRatio="none" shape-rendering="crispEdges" aria-hidden="true">
  {#each pixels as p (`${p.x},${p.y}`)}
    <rect x={p.x} y={p.y} width="1.03" height="1.03" fill={p.fill} />
  {/each}
</svg>

<style>
  svg {
    display: block;
    width: 100%;
    height: 100%;
  }
</style>
