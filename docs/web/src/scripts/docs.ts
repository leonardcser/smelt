// What docs pages do in the browser: tabs, copy buttons and recordings.
import { copy } from "./clipboard";

// ── tabs ────────────────────────────────────────────────────────────

for (const set of document.querySelectorAll<HTMLElement>("[data-tabs]")) {
  const tabs = [...set.querySelectorAll<HTMLButtonElement>(":scope > .tabs > [role=tab]")];
  const panel = (tab: HTMLElement) => document.getElementById(tab.getAttribute("aria-controls")!)!;
  const select = (chosen: HTMLElement) => {
    for (const tab of tabs) {
      const on = tab === chosen;
      tab.setAttribute("aria-selected", String(on));
      tab.tabIndex = on ? 0 : -1;
      panel(tab).hidden = !on;
    }
  };
  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => select(tab));
    tab.addEventListener("keydown", (event) => {
      const to = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: -1 }[event.key];
      if (to === undefined) return;
      event.preventDefault();
      const next = tabs.at(to % tabs.length)!;
      select(next);
      next.focus();
    });
  });
}

/** Opens the tab or the fold that holds the section the address names. */
function reveal() {
  const target = location.hash && document.getElementById(decodeURIComponent(location.hash.slice(1)));
  if (!target) return;
  const fold = target.closest("details");
  if (fold) fold.open = true;
  const panel = target.closest<HTMLElement>("[role=tabpanel][hidden]");
  if (panel) document.getElementById(panel.getAttribute("aria-labelledby")!)!.click();
  if (fold || panel) target.scrollIntoView();
}
addEventListener("hashchange", reveal);
reveal();

// ── copying ─────────────────────────────────────────────────────────

/** Says how it went on the button for a moment. */
function report(button: HTMLElement, worked: boolean) {
  const idle = (button.dataset.idle ??= button.textContent!);
  button.textContent = worked ? "Copied" : "Copying failed";
  setTimeout(() => (button.textContent = idle), 1600);
}

for (const block of document.querySelectorAll<HTMLElement>(".codeblock")) {
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = "Copy";
  button.addEventListener("click", async () => report(button, await copy(block.querySelector("code")!.textContent!)));
  block.append(button);
}

for (const button of document.querySelectorAll<HTMLElement>("[data-copy-page]")) {
  button.addEventListener("click", async () => {
    try {
      const response = await fetch(button.dataset.copyPage!);
      report(button, response.ok && (await copy(await response.text())));
    } catch {
      report(button, false);
    }
  });
}

// ── recordings ──────────────────────────────────────────────────────

const recordings = document.querySelectorAll<HTMLElement>("[data-replay]:not([data-card])");
if (recordings.length) import("./replay.js").then(() => recordings.forEach(window.smeltReplay.mount));
