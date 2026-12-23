// What the page tells its statusline.
export const bar = $state({
  /** Single keys move the page. */
  keys: true,
  /** A message to show for a moment; a new object shows it again. */
  notice: null as { text: string } | null,
});
