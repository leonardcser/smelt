<script lang="ts">
  // What a section says: a heading, a sentence and one place to go next.
  import type { Snippet } from "svelte";

  interface Props {
    title: string;
    text: string;
    more: string;
    href: string;
    /** What the sentence leads to, before the link. */
    children?: Snippet;
  }
  let { title, text, more, href, children }: Props = $props();
</script>

<div>
  <h2>{title}</h2>
  <p>{text}</p>
  {@render children?.()}
  <p><a class="link" {href}>{more}</a></p>
</div>

<style>
  p {
    max-width: var(--measure, 42ch);
    margin-top: 0.6rem;
  }
</style>
