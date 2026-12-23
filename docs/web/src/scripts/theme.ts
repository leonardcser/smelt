// Light or dark: what the system asks for, until someone picks one here.
// Base.astro sets it on <html> before the page shows.
const KEY = "smelt-theme";

export type Scheme = "light" | "dark";
export const scheme = () => document.documentElement.dataset.scheme as Scheme;

/** Calls `change` whenever the colors switch and returns its cleanup. */
export function onScheme(change: () => void): () => void {
  const watcher = new MutationObserver(change);
  watcher.observe(document.documentElement, { attributes: true, attributeFilter: ["data-scheme"] });
  return () => watcher.disconnect();
}

export function flip() {
  document.documentElement.dataset.scheme = scheme() === "dark" ? "light" : "dark";
  try {
    localStorage.setItem(KEY, scheme());
  } catch {
    // Storage can be blocked. The choice lasts until the page closes.
  }
}

/** Keeps to the system's colors while nobody picked here. */
export function follow() {
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", (system) => {
    try {
      if (localStorage.getItem(KEY)) return;
    } catch {
      // Then nobody could save a choice.
    }
    document.documentElement.dataset.scheme = system.matches ? "dark" : "light";
  });
}
