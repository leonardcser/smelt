// Checks every link inside the built site: that its page exists and holds the
// section it names. Released docs keep their old text, so there it only warns.
import { existsSync, globSync, readFileSync } from "node:fs";

const site = new URL("../dist/", import.meta.url).pathname;
const pages = globSync("**/*.html", { cwd: site });
const read = new Map<string, { ids: Set<string>; html: string }>();

function open(file: string) {
  let page = read.get(file);
  if (!page) {
    const html = readFileSync(site + file, "utf8").replace(/<pre\b.*?<\/pre>/gs, "");
    page = { html, ids: new Set([...html.matchAll(/ id="([^"]+)"/g)].map(([, id]) => id)) };
    read.set(file, page);
  }
  return page;
}

const broken = new Map<string, string>();
for (const file of pages) {
  const here = `/${file.replace(/index\.html$/, "")}`;
  for (const [, to] of open(file).html.matchAll(/ (?:href|src|data-replay|data-stills)="([^"]+)"/g)) {
    if (/^[a-z]+:|^\/\//i.test(to)) continue;
    const url = new URL(to.replaceAll("&amp;", "&"), `https://site${here}`);
    const path = decodeURIComponent(url.pathname);
    const target = path.endsWith("/") ? `${path}index.html` : path;
    if (!existsSync(site + target)) broken.set(`${here} -> ${to}`, here);
    else if (
      url.hash &&
      target.endsWith(".html") &&
      !open(target.slice(1)).ids.has(decodeURIComponent(url.hash.slice(1)))
    )
      broken.set(`${here} -> ${to} (no such section)`, here);
  }
}

const released = [...broken].filter(([, page]) => /^\/(v\d|latest\/)/.test(page));
for (const [link] of broken) console.log(link);
console.log(`${pages.length} pages, ${broken.size} broken links, ${released.length} of them in released docs`);
process.exit(broken.size > released.length ? 1 : 0);
