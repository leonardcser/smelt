// Records the homepage's sessions to docs/docs/assets/replays/home/<name>.json,
// where the docs use some of them too. Each opens on finished work,
// goes straight to what it shows and takes a few seconds. In "Move around like in an editor", someone
// jumps, searches and opens a file in the conversation. In "Open anything next to the chat", someone
// edits a file, moves a window and uses a shell. In "Make it yours", the look changes.
//
//   bun src/home.ts               # every session
//   bun src/home.ts jump find     # only these
//
// SHOTS_SLOT=<n> gives a run its own home, project and tmux server, so several record at once.
import path from "node:path";
import { keycaps, pack } from "./replay";
import { run, type Step } from "./session";

const out = path.resolve(import.meta.dir, "../../docs/assets/replays/home");
const plugins = path.resolve(import.meta.dir, "../gallery");

const COLS = 84;
const ROWS = 26;
const DONE = /─ (● )?done/;

interface Session {
  /** What was asked before. */
  before: string[];
  steps: Step[];
  /** Have the camera zoom in on the cursor, for one about typing or moving it. */
  zoom?: boolean;
  /** Whether to show the keys pressed. */
  keys?: boolean;
  vim?: boolean;
  /** Extra `init.lua`. */
  init?: string;
}

const FIX = "the timer shows 1:5 instead of 1:05. fix it";
const WHAT = "what does format_time do?";
const ZERO = "how do I fix the missing zero?";
const TOUR = "give me a quick tour of this project";

const SESSIONS: Record<string, Session> = {
  jump: {
    before: [WHAT, ZERO, TOUR],
    zoom: true,
    steps: [{ key: "M-S-Up" }, { pause: 1300 }, { key: "M-S-Up" }, { pause: 1300 }, { key: "M-S-Up" }],
  },
  find: {
    before: [ZERO, TOUR],
    zoom: true,
    steps: [
      { press: ["C-w", "k"], gap: 200 },
      { pause: 300 },
      { press: ["/"], gap: 250 },
      { type: "seconds" },
      { pause: 300 },
      { key: "Enter" },
      { pause: 900 },
      { press: ["n", "n"], gap: 900 },
    ],
  },
  open: {
    before: [ZERO, TOUR, WHAT],
    zoom: true,
    vim: true,
    steps: [
      { press: ["C-w", "k"], gap: 200 },
      { pause: 300 },
      { press: ["?"], gap: 250 },
      { type: "src/format" },
      { pause: 300 },
      { key: "Enter" },
      { pause: 900 },
      { press: ["g", "f"], gap: 250 },
      { pause: 1000 },
      { press: ["j", "j"], gap: 300 },
      { pause: 300 },
      { press: ["a"], gap: 300 },
    ],
  },
  edit: {
    before: [FIX],
    zoom: true,
    steps: [
      { type: "/edit countdown" },
      { pause: 400 },
      { key: "Enter" },
      { wait: /left: u32/ },
      { pause: 500 },
      { press: ["Down", "Down", "Down", "Down", "End"], gap: 70 },
      { key: "Enter" },
      { type: "pub paused: bool," },
      { pause: 300 },
      { key: "M-p" },
      { pause: 200 },
      { glide: { to: /impl Countdown/, col: 46, from: [60, 20], over: 500, hold: 200 } },
      { drag: { grab: /impl Countdown/, col: 46, dx: -14, over: 900 } },
    ],
  },
  window: {
    before: [FIX],
    steps: [
      { key: "F12" },
      { wait: /inspector/ },
      { glide: { to: /inspector/, col: 70, from: [50, 22], over: 700, hold: 200 } },
      { drag: { grab: /inspector/, col: 70, dx: -22, dy: 8, over: 1000 } },
      { pause: 400 },
      { drag: { grab: /inspector/, col: 48, dx: 22, dy: -4, over: 900 } },
    ],
  },
  shell: {
    before: [FIX],
    zoom: true,
    steps: [
      { type: "/shell" },
      { pause: 300 },
      { key: "Enter" },
      { wait: /^\$ *$/m },
      { pause: 200 },
      { type: "git commit -am 'fix timer'" },
      { pause: 200 },
      { key: "Enter" },
      { wait: /1 file changed/ },
    ],
  },
  themes: {
    before: [FIX],
    steps: [
      { type: "/theme", instant: true },
      { key: "Enter" },
      { pause: 400 },
      // The light ones need a light terminal.
      { type: "dark" },
      { pause: 700 },
      { press: ["Down", "Down", "Down"], gap: 900 },
      { key: "Enter" },
    ],
  },
  looks: {
    before: [FIX],
    // Each press of F9 loads the next plugin.
    keys: false,
    init: `
local looks = smelt.state.get("looks")
local on = ({ "bubbles", "timeline", "panels" })[looks.at or 0]
if on then dofile("${plugins}/" .. on .. ".lua") end
smelt.keymap.set("", "<F9>", function()
  looks.at = (looks.at or 0) + 1
  smelt.reload()
end)
`,
    steps: [
      { type: "thanks!", instant: true },
      { key: "Enter" },
      { wait: /Anytime/ },
      { pause: 1000 },
      { start: true },
      { pause: 500 },
      { key: "F9" },
      { pause: 1700 },
      { key: "F9" },
      { pause: 1700 },
      { key: "F9" },
    ],
  },
  sidebar: {
    before: [],
    init: `dofile("${plugins}/sidebar.lua")\n`,
    steps: [
      { type: FIX, instant: true },
      { key: "Enter" },
      { start: true },
      { until: DONE },
      { pause: 500 },
      { glide: { to: /M format/, from: [50, 14], over: 600, hold: 200 } },
      // A click.
      { drag: { grab: /M format/, col: 66, over: 0 } },
      { pause: 500 },
      { key: "Enter" },
      { pause: 1500 },
      { press: ["q"] },
    ],
  },
};

/** The scripted provider as a local model, so a session reads as running on ollama. */
const provider = (port: number | null) => `smelt.provider.register("ollama", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:${port}/v1",
  models = { { name = "qwen4:35b-a3b", context_window = 32768 } },
})
smelt.settings.show_cost = false
smelt.settings.transcript = { view = { tools = { write_file = "collapsed" } } }
require("smelt.plugins.grep")
`;

async function record({ before, steps, zoom = false, keys = true, vim = false, init = "" }: Session) {
  const turns = before.flatMap((ask): Step[] => [{ type: ask, instant: true }, { key: "Enter" }, { until: DONE }]);
  const { frames, keylog, pointer } = await run([...turns, { pause: 1500 }, { start: true }, { pause: 500 }, ...steps, { pause: 1000 }], {
    scheme: "dark",
    cols: COLS,
    rows: ROWS,
    typeDelay: 45,
    wordDelay: 40,
    live: false,
    vim,
    tps: false,
    recordEvery: 60,
    home: true,
    args: ["--mode", "yolo", "--model", "ollama/qwen4:35b-a3b"],
    init: (port) => provider(port) + init,
  });
  return pack(frames, { cols: COLS, rows: ROWS, turns: true, pointer, cursor: zoom, ...(keys ? { keys: keycaps(keylog, frames) } : {}) });
}

const wanted = process.argv.slice(2);
for (const name of wanted.length ? wanted : Object.keys(SESSIONS)) {
  if (!SESSIONS[name]) throw new Error(`unknown session ${name}`);
  const replay = await record(SESSIONS[name]);
  await Bun.write(path.join(out, `${name}.json`), JSON.stringify(replay));
  console.log(`${name}: ${replay.frames.length} frames, ${(replay.frames.reduce((n, f) => n + f.ms, 0) / 1000).toFixed(1)} s`);
}
