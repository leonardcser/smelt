// Renders a replay frame by frame with the site's own player (docs/web/src/scripts/replay.js) in
// headless Chromium, for the README GIF, so it looks exactly like the docs.
import { chromium } from "playwright-core";
import path from "node:path";

const root = path.resolve(import.meta.dir, "..");
const web = path.resolve(root, "../web/src");
const replays = path.resolve(root, "../docs/assets/replays");
const fonts = path.join(root, "node_modules/jetbrains-mono/fonts/webfonts");

/** Each frame of `docs/docs/assets/replays/<name>.json` with `cell` px wide columns, and how long it shows. */
export async function renderReplay(name: string, cell = 9): Promise<{ pngs: Buffer[]; ms: number[] }> {
  const replay = await Bun.file(path.join(replays, `${name}.json`)).json();
  // Frame the terminal on the wallpaper without reserving space for the docs keycaps.
  const page = `<!doctype html><meta charset="utf-8">
<link rel="stylesheet" href="/term.css">
<style>
  @font-face{font-family:"JetBrains Mono";font-weight:400;src:url(/__fonts/JetBrainsMono-Regular.woff2)}
  @font-face{font-family:"JetBrains Mono";font-weight:700;src:url(/__fonts/JetBrainsMono-Bold.woff2)}
  @font-face{font-family:"Symbols Nerd Font Mono";src:url(/symbols.woff2);unicode-range:U+E000-F8FF,U+F0000-FFFFD}
  :root{--mono:"JetBrains Mono","Symbols Nerd Font Mono",monospace;--term-bg:#000;--term-fg:#e8dfd6}
  body{margin:0}
  .term__keys{display:none}
  figure.term{
    width:${replay.cols * cell}px;
    padding:clamp(0.75rem,4vw,2.5rem);
    background:#3a0f1e url(/wallpaper.jpg) center / cover no-repeat;
  }
</style>
<figure class="term" data-replay="/replay.json"><pre class="term__screen"></pre></figure>
<script src="/replay.js"></script><script>smeltReplay.mount(document.querySelector("figure"))</script>`;
  const files: Record<string, string> = {
    "/term.css": path.join(web, "styles/term.css"),
    "/replay.js": path.join(web, "scripts/replay.js"),
    "/symbols.woff2": path.join(web, "fonts/SymbolsNerdFontMono-subset.woff2"),
    "/wallpaper.jpg": path.join(import.meta.dir, "wallpaper.jpg"),
    "/replay.json": path.join(replays, `${name}.json`),
  };
  const server = Bun.serve({
    port: 0,
    fetch(req) {
      const url = new URL(req.url).pathname;
      if (url === "/") return new Response(page, { headers: { "content-type": "text/html" } });
      if (url.startsWith("/__fonts/")) return new Response(Bun.file(path.join(fonts, path.basename(url))));
      return files[url] ? new Response(Bun.file(files[url])) : new Response(null, { status: 404 });
    },
  });
  const browser = await chromium.launch({ executablePath: process.env.CHROME_PATH });
  try {
    const tab = await browser.newPage({ viewport: { width: replay.cols * cell + 100, height: 1000 } });
    await tab.goto(server.url.href);
    const figure = tab.locator("figure.term");
    await figure.evaluate(async (el) => {
      const r = (el as unknown as { __replay: { load(): Promise<void>; pause(): void } }).__replay;
      await r.load();
      r.pause();
      await document.fonts.ready;
    });
    const pngs: Buffer[] = [];
    for (let n = 0; n < replay.frames.length; n++) {
      await figure.evaluate((el, n) => (el as unknown as { __replay: { show(n: number, jump: boolean): void } }).__replay.show(n, n === 0), n);
      pngs.push(await figure.screenshot());
    }
    return { pngs, ms: replay.frames.map((f: { ms: number }) => f.ms) };
  } finally {
    await browser.close();
    server.stop(true);
  }
}
