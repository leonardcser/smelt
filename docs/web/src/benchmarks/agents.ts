// What the site says about each agent, from Harness Lab's resource benchmark
// (harness-resource-bench, 2026-12-11-full).
import claudeCode from "../icons/agent/claude-code.svg?raw";
import codex from "../icons/agent/codex.svg?raw";
import fx from "../icons/agent/fx.svg?raw";
import omp from "../icons/agent/omp.svg?raw";
import opencode from "../icons/agent/opencode.svg?raw";
import pi from "../icons/agent/pi.svg?raw";
import smelt from "../icons/agent/smelt.svg?raw";

/** Each agent's name and mark. Its color is `--agent-<id>`, as on Harness Lab. */
export const agents = {
  smelt: { name: "smelt", icon: smelt },
  fx: { name: "fx", icon: fx },
  pi: { name: "pi", icon: pi },
  "claude-code": { name: "Claude Code", icon: claudeCode },
  codex: { name: "Codex", icon: codex },
  omp: { name: "omp", icon: omp },
  opencode: { name: "opencode", icon: opencode },
};
export type Id = keyof typeof agents;
export const color = (id: Id) => `var(--agent-${id})`;

/** The median of the runs, with the lowest and the highest one. */
export interface Result {
  id: Id;
  value: number;
  lo?: number;
  hi?: number;
}
export interface Measure {
  title: string;
  unit: "ms" | "s" | "MiB";
  /** Best first. */
  results: Result[];
}

const ranked = (rows: [Id, number, number?, number?][]): Result[] =>
  rows.map(([id, value, lo, hi]) => ({ id, value, lo, hi }));

export const memory: Measure = {
  title: "Memory after 64 turns",
  unit: "MiB",
  results: ranked([
    ["smelt", 93, 92, 97],
    ["fx", 183, 146, 212],
    ["pi", 188, 184, 197],
    ["claude-code", 207, 205, 208],
    ["codex", 389, 388, 391],
    ["omp", 665, 661, 682],
    ["opencode", 683, 677, 691],
  ]),
};
export const startup: Measure = {
  title: "Startup",
  unit: "ms",
  results: ranked([
    ["fx", 5, 5, 11],
    ["codex", 22, 21, 22],
    ["smelt", 24, 23, 24],
    ["claude-code", 95, 90, 104],
    ["omp", 132, 125, 141],
    ["opencode", 249, 245, 266],
    ["pi", 266, 262, 266],
  ]),
};
export const idle: Measure = {
  title: "CPU in 5 idle minutes",
  unit: "ms",
  results: ranked([
    ["smelt", 0.6],
    ["fx", 41],
    ["codex", 49, 48, 50],
    ["pi", 96, 89, 96],
    ["claude-code", 141, 136, 146],
    ["opencode", 960, 943, 1003],
    ["omp", 1600, 1574, 1614],
  ]),
};
export const start: Measure = {
  title: "Memory at start",
  unit: "MiB",
  results: ranked([
    ["fx", 5],
    ["smelt", 22, 21, 22],
    ["pi", 117, 106, 118],
    ["claude-code", 120, 119, 120],
    ["codex", 122, 121, 123],
    ["omp", 292, 275, 302],
    ["opencode", 453, 436, 463],
  ]),
};
export const work: Measure = {
  title: "CPU on a task with 24 tool calls",
  unit: "s",
  results: ranked([
    ["claude-code", 1.6],
    ["pi", 3.2],
    ["codex", 3.3],
    ["opencode", 4.8],
    ["fx", 5.0, 5.0, 5.1],
    ["smelt", 5.5, 5.4, 5.5],
    ["omp", 8.6, 8.6, 8.7],
  ]),
};
export const size: Measure = {
  title: "Install size",
  unit: "MiB",
  results: ranked([
    ["fx", 10],
    ["smelt", 44],
    ["opencode", 262],
    ["claude-code", 287],
    ["omp", 309],
    ["pi", 399],
    ["codex", 474],
  ]),
};

export const format = (value: number, unit: Measure["unit"]) =>
  unit === "ms" && value >= 1000 ? `${value / 1000} s` : `${unit === "s" ? value.toFixed(1) : value} ${unit}`;

/** What was measured, and when. */
export const run = {
  dates: "December 11 to 13, 2026",
  versions: {
    smelt: "0.10.0",
    pi: "1.9.1",
    codex: "0.177.1",
    "claude-code": "2.1.341",
    opencode: "2.5.1",
    omp: "19.5.0",
    fx: "0.0.20",
  } satisfies Record<Id, string>,
};

/** Turns after which memory was measured in the long session. */
export const turns = [1, 4, 16, 32, 64];
/** Memory in MiB after each of `turns`. */
export const growth: Record<Id, number[]> = {
  smelt: [40, 58, 81, 88, 93],
  fx: [9, 16, 51, 95, 183],
  pi: [121, 130, 172, 178, 188],
  "claude-code": [144, 165, 180, 189, 207],
  codex: [299, 319, 345, 358, 389],
  omp: [345, 420, 558, 584, 665],
  opencode: [382, 469, 575, 610, 683],
};
