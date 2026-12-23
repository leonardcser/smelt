// Renders the card that links to the site show. The site serves the checked-in PNG.
import { readFileSync } from "node:fs";
import { mkdir } from "node:fs/promises";
import path from "node:path";
import { chromium } from "playwright-core";

const root = path.resolve(import.meta.dir, "..");
const out = path.join(root, ".cache/social/card.png");
const homeTitle = "A lightweight coding agent for your terminal";

const inlined = (file: string, type: string) => `data:${type};base64,${readFileSync(path.join(root, file)).toString("base64")}`;
const logo = inlined("../docs/logo-dark.svg", "image/svg+xml");
const font = (name: string) =>
  inlined(`node_modules/@fontsource-variable/${name}/files/${name}-latin-wght-normal.woff2`, "font/woff2");

export function escapeHtml(value: string): string {
  return value.replace(
    /[&<>"']/g,
    (char) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[char]!,
  );
}

export function card(title: string, section: string): string {
  return `<!doctype html><html lang="en"><meta charset="utf-8"><title>${escapeHtml(title)}</title>
<style>
@font-face{font-family:Display;src:url(${font("funnel-display")});font-weight:300 800}
@font-face{font-family:Text;src:url(${font("funnel-sans")});font-weight:300 800}
/* The site's dark colors and headings. */
body{box-sizing:border-box;display:flex;flex-direction:column;justify-content:space-between;width:1200px;height:630px;margin:0;padding:72px 80px 76px;color:#ece5df;background:#121212}
img{width:240px}
h1{margin:0;font:500 84px/1.1 Display;text-wrap:balance}
p{margin:0 0 16px;font:400 36px/1.3 Text;color:#a89c93}
</style><body><img src="${logo}" alt="smelt">
<div>${section ? `<p>${escapeHtml(section)}</p>` : ""}<h1>${escapeHtml(title)}</h1></div></body></html>`;
}

async function generate() {
  const browser = await chromium.launch({ executablePath: process.env.CHROME_PATH });
  try {
    const page = await browser.newPage({ viewport: { width: 1200, height: 630 } });
    await page.setContent(card(process.argv[2] ?? homeTitle, process.argv[3] ?? ""));
    await page.evaluate(async () => {
      await document.fonts.ready;
      // A long title shrinks until it takes two lines.
      const title = document.querySelector("h1")!;
      const size = () => parseFloat(getComputedStyle(title).fontSize);
      while (title.offsetHeight > size() * 2.3) {
        if (size() < 30) throw new Error("The title does not fit");
        title.style.fontSize = `${size() - 2}px`;
      }
    });
    await mkdir(path.dirname(out), { recursive: true });
    await page.screenshot({ path: out });
    console.log(out);
  } finally {
    await browser.close();
  }
}

if (import.meta.main) await generate();
