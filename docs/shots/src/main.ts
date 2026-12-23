import { mkdir } from "node:fs/promises";
import path from "node:path";
import { syncFigures } from "./figures";
import { encodeGif } from "./gif";
import { renderReplay } from "./render";
import { cursorAt, keycaps, plain } from "./replay";
import { scenes, stills, type Scene } from "./scenes";
import { run, type Frame, type KeyEvent, type KittyImage, type RunOptions, type Scheme, type SpeedMark } from "./session";

const repo = path.resolve(import.meta.dir, "../../..");
const replaysDir = path.join(repo, "docs/docs/assets/replays");
const cols = 110;
const base: RunOptions = { scheme: "dark", cols, rows: 30, typeDelay: 0, wordDelay: 0, live: false, vim: false, tps: false, recordEvery: 0 };

/** Each `shot` of the stills run becomes a one-frame replay of its top `rows` lines. */
async function makeStills() {
  const { captures } = await run(stills, base);
  for (const c of captures) {
    const ansi = c.ansi.split("\n").slice(0, c.rows).join("\n");
    await writeReplay(c.name, { cols, rows: c.rows }, [{ ansi, cols, rows: c.rows, keys: [], ms: END_HOLD_MS }]);
  }
}

type Recording = { frames: Frame[]; keylog: KeyEvent[]; marks: SpeedMark[]; images?: Record<number, KittyImage> };

/** Unless a scene is `realtime`, stretches with no typing nearby (boot, model thinking, tool runs) play this many times faster. */
const IDLE_SPEEDUP = 3;
const IDLE_BEFORE_MS = 1500;
const IDLE_AFTER_MS = 500;
/** How long the screen before the first keystroke shows. */
const LEAD_MS = 600;
/** How long a `fromSubmit` scene shows its prompt, just sent, before it moves on. */
const PROMPT_MS = 1200;
/** The last screen is held this long so the result can be read. */
const END_HOLD_MS = 2000;

type Moment = { ansi: string; cols: number; rows: number; keys: string[]; ms: number };

const framesFile = (name: string) => path.join(import.meta.dir, `../.cache/frames/${name}.json`);

async function record(scene: Scene): Promise<Recording> {
  const opts: RunOptions = { ...base, scheme: scene.scheme ?? "dark", cols: scene.cols ?? cols, rows: scene.rows ?? 30, typeDelay: 55, live: !scene.mock, wordDelay: 25, vim: scene.vim ?? false, plugins: scene.plugins, projectFiles: scene.projectFiles, tps: true, recordEvery: 100, kitty: scene.kitty };
  const { frames, keylog, marks, images } = await run(scene.steps, opts);
  return { frames, keylog, marks, images };
}

/** Collapses a recording into unique screens (and overlays), each lasting as long as its run, at playback speed. */
function timeline(rec: Recording, scene: Scene): Moment[] {
  const { keylog, marks = [] } = rec;
  const frames = rec.frames.map((f) => ({ ...f, cols: f.cols ?? scene.cols ?? cols, rows: f.rows ?? scene.rows ?? 30 }));
  // Smelt takes a moment to draw; skip the blank screen before it appears.
  const firstDrawn = frames.findIndex((f) => plain(f.ansi).trim() !== "");
  frames.splice(0, Math.max(firstDrawn, 0));
  // Open just before the first keystroke, past smelt's boot, on the first prompt just sent (past
  // the startup logo), or on the first screen a scene asks for.
  const sent = scene.fromSubmit ? keylog.find((k) => k.label === "⏎") : undefined;
  const first = scene.from
    ? frames.findIndex((f) => scene.from!.test(plain(f.ansi)))
    : sent
      ? frames.findIndex((f) => f.at > sent.at)
      : frames.findIndex((f) => f.at > (keylog[0]?.at ?? 0) - LEAD_MS) - 1;
  frames.splice(0, Math.max(first, 0));
  const keysAt = keycaps(keylog, rec.frames);
  const idleAt = (t: number) => !keylog.some((k) => k.at > t - IDLE_BEFORE_MS && k.at < t + IDLE_AFTER_MS);
  const moments: Moment[] = [];
  for (const [i, f] of frames.entries()) {
    const last = i === frames.length - 1;
    const marked = marks.findLast((k) => k.at <= f.at)?.speed ?? 1;
    const speed = scene.realtime ? marked : idleAt(f.at) ? IDLE_SPEEDUP : 1;
    const ms = last ? END_HOLD_MS : (frames[i + 1].at - f.at) / speed;
    const keys = keysAt(f.at);
    const prev = moments.at(-1);
    if (prev?.ansi === f.ansi && prev.cols === f.cols && prev.rows === f.rows && prev.keys.join() === keys.join()) prev.ms += ms;
    else moments.push({ ansi: f.ansi, cols: f.cols, rows: f.rows, keys, ms });
  }
  if (moments.length) moments[0].ms = sent ? (scene.promptMs ?? PROMPT_MS) : Math.min(moments[0].ms, LEAD_MS);
  return moments;
}

/**
 * The site plays these in the browser as real text (see docs/web/src/scripts/replay.js).
 * Each frame lists its screen lines, with `null` for a line unchanged since the previous frame.
 * `k` is the keys to overlay, when the scene shows them, and `c` the cell the cursor went to, when
 * it follows the cursor. `img` holds the Kitty graphics images the screens place, by id; a `photo`
 * keeps its colors in the light scheme. `scheme: "light"` marks a recording made on a light terminal.
 */
async function writeReplay(name: string, size: { cols: number; rows: number; scheme?: Scheme }, moments: Moment[], images: Record<number, KittyImage> = {}, cursor = false) {
  const file = path.join(replaysDir, `${name}.json`);
  let prev: string[] = [];
  let on: string | undefined;
  const frames = moments.map((m) => {
    const lines = m.ansi.replace(/\n$/, "").split("\n");
    const l = lines.map((line, i) => (line === prev[i] ? null : line));
    prev = lines;
    const at = cursor ? cursorAt(lines) : null;
    const went = cursor && `${at}` !== on;
    on = `${at}`;
    return {
      ms: Math.round(m.ms),
      l,
      ...(m.keys.length ? { k: m.keys } : {}),
      ...(went ? { c: at } : {}),
      ...(m.cols !== size.cols || m.rows !== size.rows ? { cols: m.cols, rows: m.rows } : {}),
    };
  });
  await mkdir(replaysDir, { recursive: true });
  const img = Object.keys(images).length ? { img: images } : {};
  await Bun.write(file, JSON.stringify({ ...size, ...img, frames }));
  console.log("wrote", path.relative(repo, file), `from ${frames.length} frames`);
}

async function makeScene(name: string, scene: Scene) {
  // The recording is the slow, billed part; `--cached` re-renders the last one.
  let rec: Recording;
  if (process.argv.includes("--cached")) {
    rec = await Bun.file(framesFile(name)).json();
  } else {
    rec = await record(scene);
    await Bun.write(framesFile(name), JSON.stringify(rec));
  }
  const moments = timeline(rec, scene);
  await writeReplay(name, { cols: scene.cols ?? cols, rows: scene.rows ?? 30, ...(scene.scheme === "light" ? { scheme: scene.scheme } : {}) }, moments, rec.images, scene.cursor);
  if (scene.readme) {
    const { pngs, ms } = await renderReplay(name);
    const file = path.join(repo, "assets/demo.gif");
    await encodeGif(pngs, ms, file);
    console.log("wrote", path.relative(repo, file), `from ${pngs.length} frames`);
  }
}

const [cmd = "all", ...rest] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
if (!["stills", "record", "all"].includes(cmd)) {
  console.error(`usage: bun src/main.ts [stills|record|all] [${Object.keys(scenes).join("|")}] [--cached]`);
  process.exit(2);
}
if (cmd === "stills" || cmd === "all") await makeStills();
if (cmd === "record" || cmd === "all") {
  for (const name of rest.length ? rest : Object.keys(scenes)) {
    if (!scenes[name]) throw new Error(`unknown scene ${name}`);
    await makeScene(name, scenes[name]);
  }
}
await syncFigures();
