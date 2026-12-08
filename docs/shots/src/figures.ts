// Every <figure class="term"> in the docs names its recording's size and whether it shows keys,
// so the stylesheet reserves its height before the recording loads. This rewrites those
// attributes from the recordings, after a run changes any of them.
import { Glob } from "bun";
import { existsSync } from "node:fs";
import path from "node:path";

const docs = path.resolve(import.meta.dir, "../..");
const FIGURE = /<figure(\s+)class="term(?: term--keys)?"(?:(\s+)style="--cols: \d+; --rows: \d+")?(\s+[^>]*?data-replay="([^"]+)")/g;

export async function syncFigures() {
  const pages = [...new Glob("docs/**/*.md").scanSync(docs), "overrides/home.html"];
  for (const page of pages) {
    const file = path.join(docs, page);
    const text = await Bun.file(file).text();
    const replays = new Map<string, { cols: number; rows: number; frames: { k?: unknown[] }[] }>();
    for (const [, , , , src] of text.matchAll(FIGURE)) {
      const json = path.join(docs, "docs", src.slice(src.indexOf("assets/")));
      if (existsSync(json)) replays.set(src, await Bun.file(json).json());
    }
    const next = text.replace(FIGURE, (figure, gap: string, styleGap: string | undefined, rest: string, src: string) => {
      const r = replays.get(src);
      if (!r) return figure;
      const keys = r.frames.some((f) => f.k?.length) ? " term--keys" : "";
      return `<figure${gap}class="term${keys}"${styleGap ?? " "}style="--cols: ${r.cols}; --rows: ${r.rows}"${rest}`;
    });
    if (next !== text) {
      await Bun.write(file, next);
      console.log("sized figures in", path.relative(docs, file));
    }
  }
}
