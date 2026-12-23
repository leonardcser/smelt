// The search box: `/` or Ctrl+K opens it, the arrows walk through what it finds.
interface Hit {
  url: string;
  title: string;
  excerpt: string;
}
interface Found {
  url: string;
  excerpt: string;
  meta: { title: string };
  sub_results: Hit[];
}
interface Pagefind {
  init(): Promise<void>;
  options(options: object): Promise<void>;
  debouncedSearch(
    query: string,
    options: object,
    wait: number,
  ): Promise<{ results: { data(): Promise<Found> }[] } | null>;
}

const MOST = 12;
/** How long typing has to stop before the search runs, in ms. */
const REST = 100;

export function setUpSearch(dialog: HTMLDialogElement) {
  const input = dialog.querySelector("input")!;
  const status = dialog.querySelector("p")!;
  const list = dialog.querySelector("ol")!;
  let index: Promise<Pagefind> | undefined;

  function load(): Promise<Pagefind> {
    index ??= import(/* @vite-ignore */ dialog.dataset.index!).then(async (pagefind: Pagefind) => {
      await pagefind.options({ baseUrl: "/", excerptLength: 14 });
      await pagefind.init();
      return pagefind;
    });
    index.catch(() => {
      index = undefined;
      status.textContent = "Search did not load. Check your connection and type again.";
    });
    return index;
  }

  function open() {
    if (dialog.open) return;
    dialog.showModal();
    input.select();
    load();
  }

  function row({ url, title, excerpt }: Hit, page: string): HTMLLIElement {
    const item = document.createElement("li");
    const link = item.appendChild(document.createElement("a"));
    link.href = url;
    // Sections of API pages repeat the page's name.
    link.appendChild(document.createElement("b")).textContent = title.startsWith(page) ? title : `${page}: ${title}`;
    // Pagefind escapes the page's text and adds only <mark>.
    link.appendChild(document.createElement("small")).innerHTML = excerpt;
    return item;
  }

  async function search() {
    const query = input.value.trim();
    if (!query) {
      status.textContent = "";
      list.replaceChildren();
      return;
    }
    if (!list.children.length) status.textContent = "Searching...";
    const found = await (await load()).debouncedSearch(query, {}, REST);
    if (!found || query !== input.value.trim()) return;
    const pages = await Promise.all(found.results.slice(0, MOST).map((result) => result.data()));
    if (query !== input.value.trim()) return;
    list.replaceChildren(
      ...pages.map((page) => {
        const best = page.sub_results[0] ?? { url: page.url, title: page.meta.title, excerpt: page.excerpt };
        return row(best, page.meta.title);
      }),
    );
    status.textContent = pages.length ? "" : `Nothing found for "${query}".`;
    dialog.scrollTop = 0;
  }

  input.addEventListener("input", search);
  dialog.addEventListener("click", (event) => {
    if (event.target === dialog || (event.target as Element).closest("a")) dialog.close();
  });
  dialog.addEventListener("keydown", (event) => {
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    const links = [...list.querySelectorAll("a")];
    if (event.key === "Enter" && event.target === input) links[0]?.click();
    if (!step || !links.length) return;
    event.preventDefault();
    const at = links.indexOf(document.activeElement as HTMLAnchorElement) + step;
    if (at < 0) input.focus();
    else links[Math.min(at, links.length - 1)].focus();
  });

  for (const button of document.querySelectorAll("[data-search]")) {
    button.addEventListener("click", open);
    // Gives the index a head start.
    button.addEventListener("pointerenter", load, { once: true });
  }
  document.addEventListener("keydown", (event) => {
    const typing = (event.target as Element).closest("input, textarea, select, [contenteditable]");
    const slash = event.key === "/" && !typing && !event.ctrlKey && !event.metaKey && !event.altKey;
    if (!slash && !((event.ctrlKey || event.metaKey) && event.key === "k")) return;
    event.preventDefault();
    open();
  });
}
