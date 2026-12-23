// The plugin cards: a still each, which plays while someone points at it, and a filter.
import "./replay.js";

interface Player {
  hovered: boolean;
  visible: boolean;
  play(): void;
  load(): void;
  release(): void;
}
interface Card extends HTMLElement {
  __replay?: Player;
  /** A recording to show instead of the one at `data-replay`. */
  __data?: unknown;
}

const hovers = matchMedia("(hover: hover)").matches;
/** How long someone points at a card before its recording loads, in ms. */
const REST = 120;

export async function setUpGallery(root: HTMLElement) {
  const input = root.querySelector("input")!;
  const sections = [...root.querySelectorAll("section")];
  input.addEventListener("input", () => {
    const query = input.value.trim().toLowerCase();
    for (const section of sections) {
      const cards = [...section.querySelectorAll<HTMLElement>("[data-words]")];
      for (const card of cards) card.hidden = !card.dataset.words!.includes(query);
      section.hidden = cards.every((card) => card.hidden);
    }
    root.querySelector<HTMLElement>(".none")!.hidden = sections.some((section) => !section.hidden);
  });

  const cards = [...root.querySelectorAll<Card>("figure")];
  // A card without its still plays right away, as every card does without a pointer.
  const stills: Record<string, unknown> = hovers
    ? await fetch(root.dataset.stills!)
        .then((response) => response.json())
        .catch(() => ({}))
    : {};
  for (const card of cards) {
    const still = stills[card.dataset.slug!];
    if (still) {
      card.dataset.hover = "";
      card.dataset.lazy = "";
      card.__data = still;
    }
    window.smeltReplay.mount(card);
    if (!still) continue;
    const show = (playing: boolean) => {
      const player = card.__replay;
      if (!player || player.hovered === playing) return;
      player.hovered = playing;
      player.release();
      card.__data = playing ? null : still;
      if (playing) {
        player.visible = true;
        player.play();
      } else player.load();
    };
    const link = card.closest("a")!;
    let rest = 0;
    for (const event of ["mouseenter", "focus"])
      link.addEventListener(event, () => {
        clearTimeout(rest);
        rest = window.setTimeout(show, REST, true);
      });
    for (const event of ["mouseleave", "blur"])
      link.addEventListener(event, () => {
        clearTimeout(rest);
        show(false);
      });
  }
}
