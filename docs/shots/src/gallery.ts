// Records the plugin gallery (docs/docs/gallery/index.md): every plugin in its own smelt, the same size,
// in the default theme on a dark terminal, over the same exchange (the lamp fix and a thanks), so
// from one card to the next only the plugin changes. Writes each recording to
// docs/docs/assets/replays/gallery/<slug>.json, every card's poster to stills.json there, and the
// cards to docs/docs/assets/gallery.json.
//
//   bun src/gallery.ts             # record every plugin
//   bun src/gallery.ts rain pong   # record only these, then rewrite the posters and the cards
//   bun src/gallery.ts --index     # only rewrite the posters and the cards
//
// SHOTS_SLOT=<n> gives a run its own home, project and tmux server, so several record at once.
import { existsSync, readFileSync } from "node:fs";
import { mkdir, readdir, rm } from "node:fs/promises";
import path from "node:path";
import { syncFigures } from "./figures";
import { isLight, pack, plain, type Replay, screen } from "./replay";
import { run, type RunOptions, type Step } from "./session";

const repo = path.resolve(import.meta.dir, "../../..");
const plugins = path.join(import.meta.dir, "../gallery");
const out = path.join(repo, "docs/docs/assets/replays/gallery");
const index = path.join(repo, "docs/docs/assets/gallery.json");

const COLS = 60;
const ROWS = 26;
const RECORD_EVERY_MS = 100;

const LAMP = "10% off a $50 lamp makes the lamp free. fix it";
// The prompt bar once a turn is done; a working indicator of a plugin's own may leave out the dot.
const DONE = /─ (● )?done/;

type Category = "Everyday" | "Looks" | "Fun";

interface Plugin {
  slug: string;
  category: Category;
  title?: string;
  /** Its source, from the repo root; `docs/shots/gallery/<slug>.lua` by default. */
  file?: string;
  /** Ships with smelt, so nothing is installed for it. */
  bundled?: boolean;
  /** The card's line, where the plugin's own comment does not read well as one. */
  summary?: string;
  /** Typed once the exchange is done, or before it for a `live` one: `repeat` times, a moment apart. */
  cmd?: string;
  repeat?: number;
  /** Reacts to smelt at work, so the recording starts at the question, the answer streaming slowly. */
  live?: boolean;
  /** The screen smelt is ready on, for a plugin that hides the statusline's mode. */
  ready?: RegExp;
  /** The screen a turn is done on, for a plugin that redraws the prompt bar. */
  done?: RegExp;
  /** Where the card's poster is taken, to show the effect: how far into the recording, from 0 to
   * 1, or the frame where this global pattern matches most. The frame with the most text otherwise. */
  poster?: number | RegExp;
  /** Asks this instead of the lamp fix. */
  ask?: string;
  /** The screen the exchange is over on, when a plugin goes on after the turn. */
  until?: RegExp;
  /** Runs the whole exchange this many times, for an effect `cmd` sets off by clearing it away. The
   * lamp is fixed once, so these `ask` something else. */
  again?: number;
  /** What happens once the exchange is done: the mouse moving, the terminal losing focus, the snake
   * played, or steps of its own; seven seconds of waiting otherwise. */
  then?: "hover" | "blur" | { steer: number } | { steps: Step[] };
}

const SECTIONS: { name: Category; blurb: string }[] = [
  { name: "Everyday", blurb: "Small tools worth keeping." },
  { name: "Looks", blurb: "Change the theme, the chat, the prompt or the whole screen." },
  { name: "Fun", blurb: "Not useful at all." },
];

/** Notes typed into the scratch buffer, closed, and opened again to find them kept. */
const SCRATCH: Step[] = [
  { pause: 600 },
  { type: "- check rounding at 0% and 100%" },
  { key: "Enter" },
  { type: "- ask about the lamp's shipping fee" },
  { pause: 2000 },
  { key: "Escape" },
  { pause: 900 },
  { type: "/scratch", instant: true },
  { pause: 300 },
  { key: "Enter" },
  { pause: 2500 },
];

/** Every plugin, by section, in the order the gallery shows them. */
const PLUGINS: Plugin[] = [
  { slug: "sidebar", category: "Everyday", title: "Changed files", ask: "the lamp discount is wrong, fix it and clamp the percent", poster: 0.6, live: true, then: { steps: [
    { pause: 1500 }, { type: "/sidebar" }, { key: "Enter" }, { pause: 700 }, { key: "Down" }, { pause: 350 }, { key: "Down" }, { pause: 700 }, { key: "Enter" }, { pause: 1200 }, { key: "Enter" }, { pause: 2500 },
  ] } },
  { slug: "autotest", category: "Everyday", title: "Auto-test", live: true, ask: "count a percent over 100 as 100", until: /cargo test -q passed/, then: { steps: [{ pause: 3000 }] } },
  { slug: "autoformat", category: "Everyday", title: "Auto-format" },
  { slug: "scratch", category: "Everyday", title: "Scratch notes", poster: 1, cmd: "scratch", then: { steps: SCRATCH } },
  { slug: "lualine", category: "Everyday" },
  { slug: "away", category: "Everyday", poster: 0.57, then: "blur" },

  { slug: "win95", category: "Looks", title: "Windows 95", live: true },
  { slug: "c64", category: "Looks", title: "Commodore 64", live: true },
  { slug: "bubbles", category: "Looks", poster: 1 },
  { slug: "timeline", category: "Looks" },
  { slug: "panels", category: "Looks" },
  { slug: "mono", category: "Looks", poster: 1, cmd: "mono amber" },
  { slug: "shell-prompt", category: "Looks", title: "Shell prompt", done: /● done/, live: true },

  { slug: "weather", category: "Fun", poster: 0.71, cmd: "weather rain", then: { steps: ["snow", "autumn", "spring"].flatMap((kind): Step[] => [{ pause: 4500 }, { type: `/weather ${kind}`, instant: true }, { pause: 300 }, { key: "Enter" }]).concat([{ pause: 4500 }]) } },
  { slug: "snake", category: "Fun", poster: 0.6, file: "runtime/lua/smelt/plugins/snake.lua", bundled: true, cmd: "snake", then: { steer: 9000 }, summary: "Snake in a floating window while the agent works. Steer with hjkl or the arrows." },
  { slug: "flip", category: "Fun", poster: 0.25, cmd: "flip", repeat: 4 },
  { slug: "flashlight", category: "Fun", poster: 0.71, cmd: "flashlight", then: "hover" },
];

const sourceOf = (p: Plugin) => p.file ?? `docs/shots/gallery/${p.slug}.lua`;

/** The scripted provider as a local model, so a session reads as running on ollama. */
const init = (port: number | null) => `smelt.provider.register("ollama", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:${port}/v1",
  models = { { name = "qwen3.8:27b", context_window = 32768 } },
})
smelt.settings.show_cost = false
`;

/** A message sent at once, held a moment so it can be read: the clip gets to the plugin sooner. */
function say(text: string): Step[] {
  return [{ type: text, instant: true }, { pause: 700 }, { key: "Enter" }];
}

function steps(p: Plugin): Step[] {
  const command: Step[] = p.cmd
    ? Array.from({ length: p.repeat ?? 1 }, (_, i): Step[] => [{ pause: i ? 1500 : 400 }, { type: `/${p.cmd}` }, { key: "Enter" }]).flat()
    : [];
  const done = p.done ?? DONE;
  const exchange: Step[] = p.ask
    ? [...say(p.ask), { until: p.until ?? done }]
    : [...say(LAMP), { until: done }, { pause: 900 }, ...say("thanks!"), { until: /Anytime\./ }];
  const then: Step[] =
    p.then === "hover"
      ? [{ pause: 500 }, { hover: 7000 }]
      : p.then === "blur"
        ? Array.from({ length: 3 }, (): Step[] => [{ pause: 700 }, { focus: false }, { pause: 1500 }, { focus: true }]).flat().concat([{ pause: 1000 }])
        : p.then && "steer" in p.then
          ? [{ steer: p.then.steer }]
          : p.then && "steps" in p.then
            ? p.then.steps
            : [{ pause: 7000 }];
  return [
    { pause: 300 },
    ...(p.live ? command : []),
    ...Array.from({ length: p.again ?? 1 }, (_, i): Step[] => [...(i ? [{ pause: 500 }] : []), ...exchange, ...(p.live ? [] : command)]).flat(),
    ...then,
  ];
}

async function record(p: Plugin): Promise<Replay> {
  const source = readFileSync(path.join(repo, sourceOf(p)), "utf8");
  const plugins: Record<string, string> = p.bundled ? {} : { [p.slug]: source };
  const opts: RunOptions = {
    scheme: "dark", cols: COLS, rows: ROWS, typeDelay: 55, wordDelay: p.live ? 45 : 10, live: false, vim: false, tps: false,
    recordEvery: RECORD_EVERY_MS, ready: p.ready, args: ["--mode", "yolo", "--model", "ollama/qwen3.8:27b"], init, home: true, plugins,
  };
  const { frames, pointer } = await run(steps(p), opts);
  // A live one opens on smelt's first screen; the rest once the lamp is fixed.
  const first = p.live ? frames.findIndex((f) => plain(f.ansi).trim() !== "") : frames.findIndex((f) => (p.done ?? DONE).test(plain(f.ansi)));
  const kept = frames.slice(Math.max(0, first));
  return pack(kept, { cols: COLS, rows: ROWS, pointer });
}

/** The frame `p.poster` of the way into the recording, or else the one showing the most text, so a
 * card's poster is never an empty screen. */
function poster(p: Plugin, r: Replay): number {
  if (p.poster instanceof RegExp) {
    const pattern = p.poster;
    let best = 0, most = -1;
    for (let i = 0; i < r.frames.length; i++) {
      const hits = screen(r, i).reduce((n, l) => n + (plain(l).match(pattern)?.length ?? 0), 0);
      if (hits > most) [best, most] = [i, hits];
    }
    return best;
  }
  if (p.poster !== undefined) {
    const total = r.frames.reduce((t, f) => t + f.ms, 0);
    let t = 0;
    for (let i = 0; i < r.frames.length; i++) {
      t += r.frames[i].ms;
      if (t >= total * p.poster) return i;
    }
    return r.frames.length - 1;
  }
  let best = 0, most = -1;
  for (let i = 0; i < r.frames.length; i++) {
    const ink = screen(r, i).reduce((n, l) => n + plain(l).trim().length, 0);
    if (ink >= most) [best, most] = [i, ink];
  }
  return best;
}

/** The plugin's opening comment, without a leading "Name:" or "/command:": its first sentence for
 * the card, and the rest for its dialog. */
function describe(p: Plugin): { summary: string; detail: string } {
  const comment = readFileSync(path.join(repo, sourceOf(p)), "utf8")
    .split("\n")
    .filter((_, i, all) => all.slice(0, i + 1).every((l) => l.startsWith("--")))
    .map((l) => l.replace(/^--\s?/, ""))
    .join(" ")
    .trim();
  // smelt keeps its lowercase s at the start of a sentence.
  const text = comment.replace(/^(\/\S+|(?!(A|An|The) )[A-Z0-9][\w-]*( [a-z][\w-]*)?): /, "").replace(/^(?!smelt)./, (c) => c.toUpperCase());
  const first = text.match(/^(.+?[.!?])(\s|$)/)?.[1] ?? text;
  return { summary: p.summary ?? first, detail: text.slice(first.length).trim() };
}

async function writeIndex() {
  const stills: Record<string, Replay> = {};
  const items = [];
  for (const p of PLUGINS) {
    const file = path.join(out, `${p.slug}.json`);
    if (!existsSync(file)) throw new Error(`${p.slug} has no recording; run bun src/gallery.ts ${p.slug}`);
    const r = JSON.parse(readFileSync(file, "utf8")) as Replay;
    const light = isLight(screen(r, r.frames.length - 1));
    if (light !== (r.scheme === "light")) {
      if (light) r.scheme = "light";
      else delete r.scheme;
      await Bun.write(file, JSON.stringify(r));
    }
    const at = poster(p, r);
    const pointer = r.frames.slice(0, at + 1).findLast((f) => f.p)?.p;
    stills[p.slug] = { cols: r.cols, rows: r.rows, ...(r.scheme ? { scheme: r.scheme } : {}), frames: [{ ms: 1000, l: screen(r, at), ...(pointer ? { p: pointer } : {}) }] };
    const { summary, detail } = describe(p);
    // The command the recording runs, else the first one the plugin registers.
    const cmd = p.cmd?.split(" ")[0] ?? readFileSync(path.join(repo, sourceOf(p)), "utf8").match(/smelt\.cmd\.register\(\s*"([^"]+)"/)?.[1];
    items.push({
      slug: p.slug,
      title: p.title ?? p.slug.charAt(0).toUpperCase() + p.slug.slice(1),
      category: p.category,
      summary,
      detail,
      command: cmd ? `/${cmd}` : null,
      source: sourceOf(p),
      code: readFileSync(path.join(repo, sourceOf(p)), "utf8"),
      bundled: p.bundled ?? false,
    });
  }
  // Recordings of plugins no longer in the gallery.
  for (const f of await readdir(out)) {
    if (f !== "stills.json" && !PLUGINS.some((p) => `${p.slug}.json` === f)) await rm(path.join(out, f));
  }
  await Bun.write(path.join(out, "stills.json"), JSON.stringify(stills));
  await Bun.write(index, `${JSON.stringify({ sections: SECTIONS, items }, null, 1)}\n`);
  console.log(`gallery.json: ${items.length} plugins`);
}

const args = process.argv.slice(2);
if (!args.includes("--index")) {
  const wanted = args.length ? args.map((s) => PLUGINS.find((p) => p.slug === s) ?? (() => { throw new Error(`unknown plugin ${s}`); })()) : PLUGINS;
  await mkdir(out, { recursive: true });
  for (const p of wanted) {
    const r = await record(p);
    const json = JSON.stringify(r);
    await Bun.write(path.join(out, `${p.slug}.json`), json);
    const s = r.frames.reduce((n, f) => n + f.ms, 0) / 1000;
    console.log(`${p.slug}: ${r.frames.length} frames, ${s.toFixed(1)} s, ${Math.round(json.length / 1000)} kB`);
  }
}
await writeIndex();
await syncFigures();
