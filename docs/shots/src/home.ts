// Records the homepage's sessions to docs/web/src/home/sessions/<name>.json. In "Make it yours", someone
// asks smelt to change itself, and it writes the Lua, reloads and changes. In "Move around like in an
// editor", someone jumps, searches and opens a file in the conversation.
//
//   bun src/home.ts               # every session
//   bun src/home.ts jump find     # only these
//
// SHOTS_SLOT=<n> gives a run its own home, project and tmux server, so several record at once.
import path from "node:path";
import { keycaps, pack, plain } from "./replay";
import { run, type Step } from "./session";

const out = path.resolve(import.meta.dir, "../../web/src/home/sessions");

const COLS = 84;
const ROWS = 26;
const DONE = /─ (● )?done/;
/** Until a sent message replaces the last one's "done". */
const SENT_MS = 700;

interface Session {
  /** What was asked before. */
  before: string[];
  steps: Step[];
  /** Show the keys someone presses, and have the camera follow the cursor. */
  moves?: boolean;
  vim?: boolean;
}

const LAMP = "10% off a $50 lamp makes the lamp free. fix it";
const BUSY = "the lamp discount is wrong, fix it and clamp the percent";
const WHAT = "what does apply_discount do?";
const ROUNDING = "how do I fix the rounding?";
const TOUR = "give me a quick tour of this project";

/** Someone asks smelt to change itself, until the answer ends with `answer`. */
const asks = (before: string, ask: string, answer: RegExp): Session => ({
  before: [before],
  steps: [{ pause: 1500 }, { type: ask }, { pause: 500 }, { key: "Enter" }, { wait: answer }, { wait: DONE }, { pause: 2100 }],
});

/** Someone moves through the conversation. */
const movesIn = (before: string[], steps: Step[], vim = false): Session => ({
  before,
  steps: [{ pause: 1200 }, ...steps, { pause: 2000 }],
  moves: true,
  vim,
});

const SESSIONS: Record<string, Session> = {
  "windows-95": asks(LAMP, "make smelt look like Windows 95", /close button work/),
  "show-less": asks(BUSY, "show me less of each tool call", /one line each/),
  "file-sidebar": asks(LAMP, "show what changed in a sidebar", /Enter opens a file/),
  jump: movesIn(
    [WHAT, ROUNDING, TOUR],
    [{ key: "M-S-Up" }, { pause: 1700 }, { key: "M-S-Up" }, { pause: 1700 }, { key: "M-S-Up" }],
  ),
  find: movesIn(
    [ROUNDING, TOUR],
    [
      { press: ["C-w", "k"], gap: 300 },
      { pause: 600 },
      { press: ["/"], gap: 400 },
      { type: "cents" },
      { pause: 500 },
      { key: "Enter" },
      { pause: 1300 },
      { press: ["n", "n", "n"], gap: 1000 },
    ],
  ),
  open: movesIn(
    [ROUNDING, TOUR],
    [
      { press: ["Escape"], gap: 600 },
      { press: ["C-w", "k"], gap: 300 },
      { pause: 700 },
      { press: ["?"], gap: 400 },
      { type: "pricing" },
      { pause: 400 },
      { key: "Enter" },
      { pause: 1200 },
      { press: ["g", "f"], gap: 350 },
      { pause: 1500 },
      { press: ["j", "j"], gap: 450 },
      { pause: 600 },
      { press: ["a"], gap: 1300 },
      { press: ["i"], gap: 400 },
      { type: "why 10?" },
    ],
    true,
  ),
};

/** The scripted provider as a local model, so a session reads as running on ollama. */
const init = (port: number | null) => `smelt.provider.register("ollama", {
  type = "openai-compatible",
  api_base = "http://127.0.0.1:${port}/v1",
  models = { { name = "qwen3.8:27b", context_window = 32768 } },
})
smelt.settings.show_cost = false
smelt.settings.transcript = { view = { tools = { write_file = "collapsed" } } }
require("smelt.plugins.grep")
`;

async function record({ before, steps, moves, vim = false }: Session) {
  const turns = before.flatMap((ask): Step[] => [{ type: ask, instant: true }, { key: "Enter" }, { until: DONE }]);
  const { frames, keylog } = await run([...turns, ...steps], {
    scheme: "dark", cols: COLS, rows: ROWS, typeDelay: 55, wordDelay: 40, live: false, vim, tps: false, recordEvery: 100, home: true,
    args: ["--mode", "yolo", "--model", "ollama/qwen3.8:27b"], init,
  });
  // It opens on the finished work.
  const sent = keylog.filter((k) => k.label === "⏎")[before.length - 1].at;
  const first = frames.findIndex((f) => f.at > sent + SENT_MS && DONE.test(plain(f.ansi)));
  return pack(frames.slice(first), { cols: COLS, rows: ROWS, turns: true, ...(moves ? { keys: keycaps(keylog, frames), cursor: true } : {}) });
}

const wanted = process.argv.slice(2);
for (const name of wanted.length ? wanted : Object.keys(SESSIONS)) {
  if (!SESSIONS[name]) throw new Error(`unknown session ${name}`);
  const replay = await record(SESSIONS[name]);
  await Bun.write(path.join(out, `${name}.json`), JSON.stringify(replay));
  console.log(`${name}: ${replay.frames.length} frames, ${(replay.frames.reduce((n, f) => n + f.ms, 0) / 1000).toFixed(1)} s`);
}
