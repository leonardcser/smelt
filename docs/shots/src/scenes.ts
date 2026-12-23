import type { Scheme, Step } from "./session";

/** Still screens embedded in the docs: a one-frame replay per `shot`. */
export const stills: Step[] = [
  { type: "explain how @src/pricing.rs applies a discount" },
  { key: "Enter" },
  { until: /─ ● done/ },
  { shot: "prompt", rows: 11 },
  { type: "move the discount rules into src/discount.rs" },
  { key: "Enter" },
  { until: /allow write_file for this session/ },
  { shot: "approval", rows: 20 },
];

/** A recorded run of the real agent against the real model, in yolo mode so nothing stops for approval. */
export type Scene = {
  /** Also render a GIF to `assets/demo.gif` for the README, which cannot run the replay player. */
  readme?: boolean;
  /** Terminal size, 110x30 unless set. */
  cols?: number;
  rows?: number;
  /** Vi keybindings in the prompt. */
  vim?: boolean;
  /** Answer with the scripted mock provider instead of the live model, so a scene can be recorded twice identically. */
  mock?: boolean;
  /** Record on a light terminal; the player shows it as is in the light scheme instead of flipping a dark one. */
  scheme?: Scheme;
  /** Record through a Kitty graphics terminal, so math renders as images. */
  kitty?: boolean;
  /** Play in real time. Otherwise stretches with no typing nearby are sped up. */
  realtime?: boolean;
  /** Have the camera follow the cursor, for a scene about moving it. */
  cursor?: boolean;
  /** Open on the first prompt just after it is sent, past the startup logo. */
  fromSubmit?: boolean;
  /** Hold the submitted prompt for this long before showing the response. */
  promptMs?: number;
  /** Open on the first screen matching this, skipping everything before it. */
  from?: RegExp;
  /** Plugins to load, keyed by module name: each is written to `lua/<name>.lua` and required from `init.lua`. */
  plugins?: Record<string, string>;
  /** Extra project files, keyed by path in the project, copied from `fixtures/` by name. */
  projectFiles?: Record<string, string>;
  steps: Step[];
};

/** The plugin from the "Anatomy of a plugin" section of docs/docs/extend/index.md. */
const helloPlugin = `local state = smelt.state.get("hello")

state.greetings = state.greetings or 0
smelt.cmd.register("hello", function(ctx)
  state.greetings = state.greetings + 1
  local name = ctx.args[1] or "world"
  smelt.notify.info("hello, " .. name)
end, { description = "greet someone" })
`;

/** For the theme replays: once the answer is in, steps through bundled themes, naming each. */
const themeCycle = (themes: string[]) => `local themes = { "${themes.join('", "')}" }
smelt.events.on("turn_end", function()
  local i = 0
  local timer
  timer = smelt.timer.every(1800, function()
    i = i + 1
    if i > #themes then return timer:remove() end
    smelt.theme.apply(themes[i])
    smelt.notify.info(smelt.theme.info(themes[i]).name)
  end)
end)
`;

/** A short answer with a heading, code and a list, recolored by a run of themes. */
const themes = (scheme: "dark" | "light", list: string[]): Scene => ({
  mock: true,
  scheme,
  from: /─ ● done/,
  realtime: true,
  cols: 80,
  rows: 24,
  plugins: { theme_cycle: themeCycle(list) },
  steps: [
    { pause: 1200 },
    { type: "how should apply_discount handle the rounding?" },
    { pause: 400 },
    { key: "Enter" },
    { until: /─ ● done/ },
    { pause: 1800 * list.length + 1500 },
  ],
});

/** The same busy turn, run without asking, in the default transcript or with `plugins` loaded. */
const busyTurn = (plugins: Record<string, string> = {}): Scene => ({
  mock: true,
  fromSubmit: true,
  cols: 100,
  rows: 32,
  plugins: {
    yolo: `smelt.settings.defaults = { model = "codex/gpt-6-luna", mode = "yolo" }\n`,
    grep: `require("smelt.plugins.grep")\n`,
    ...plugins,
  },
  steps: [
    { pause: 1200 },
    { type: "the lamp discount is wrong, fix it and clamp the percent" },
    { pause: 400 },
    { key: "Enter" },
    { until: /─ ● done/ },
    { pause: 1500 },
  ],
});

/** Opens files in Neovim instead of smelt's own editor. */
const neovim = `smelt.settings.editor.default = "external"
smelt.os.setenv("VISUAL", "nvim --clean -n -i NONE -c 'set number background=dark'")
`;

export const scenes: Record<string, Scene> = {
  /** A turn with many tool calls in the default transcript, to compare with `transcript-condensed`. */
  "transcript-default": busyTurn(),

  /** The same turn with the condensed transcript preset. */
  "transcript-condensed": busyTurn({ condensed: `smelt.settings.transcript.preset = "condensed"\n` }),

  /** Find a source file, open it in Neovim, then return without a model call. */
  files: {
    mock: true,
    realtime: true,
    cols: 130,
    rows: 28,
    plugins: {
      editor: neovim,
    },
    steps: [
      { type: "/files" },
      { key: "Enter" },
      { wait: /find files\s+6 files/ },
      { pause: 1200 },
      { type: "pricing" },
      { wait: /pricing\s+1 of 6/ },
      { pause: 1800 },
      { key: "Enter" },
      { wait: /src\/pricing\.rs\s+1,1\s+All/ },
      { pause: 2500 },
      { type: ":q" },
      { key: "Enter" },
      { wait: /○ read/ },
      { pause: 1200 },
    ],
  },

  /** Search file contents with a live preview of each match, then open the match in Neovim. */
  contents: {
    mock: true,
    realtime: true,
    cols: 130,
    rows: 28,
    plugins: {
      editor: neovim,
    },
    steps: [
      { type: "/search" },
      { key: "Enter" },
      { pause: 1500 },
      { type: "discount" },
      { pause: 1800 },
      { press: ["Up", "Up", "Up", "Up"], gap: 800 },
      { pause: 1800 },
      { key: "Enter" },
      { wait: /All/ },
      { pause: 2000 },
      { type: ":q" },
      { key: "Enter" },
      { wait: /○ read/ },
      { pause: 1200 },
    ],
  },

  /** See how the context window is used. */
  context: {
    mock: true,
    realtime: true,
    steps: [
      { pause: 1000 },
      { type: "/context" },
      { key: "Enter" },
      { pause: 3500 },
    ],
  },

  /** Math in an answer and an image the agent shows, both drawn as images by a Kitty graphics terminal. */
  graphics: {
    mock: true,
    fromSubmit: true,
    promptMs: 150,
    realtime: true,
    kitty: true,
    cols: 80,
    rows: 24,
    projectFiles: { "plots/lamp.png": "lamp.png" },
    steps: [
      { pause: 1200 },
      { type: "what are the equations for gradient descent and adam? keep it brief" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 1500 },
      { photos: true },
      { type: "show me the plot of the lamp discount" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 3000 },
    ],
  },

  /** Bundled dark themes, played in the dark scheme. */
  "themes-dark": themes("dark", ["catppuccin-mocha", "dracula", "gruvbox-dark", "nord", "solarized-dark", "one-half-dark"]),

  /** Bundled light themes, played in the light scheme. */
  "themes-light": themes("light", ["catppuccin-latte", "gruvbox-light", "solarized-light", "one-half-light", "github", "coldark-cold"]),

  /** Find a failing test, fix it, and confirm. */
  demo: {
    fromSubmit: true,
    promptMs: 150,
    readme: true,
    realtime: true,
    steps: [
      { pause: 1200 },
      { type: "the cart tests are failing, can you find the bug and fix it? run them again after" },
      { pause: 500 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 1200 },
    ],
  },

  /** Review and stage what the agent changed with /diff. */
  diff: {
    realtime: true,
    from: /─ ● done/,
    steps: [
      { speed: 4 },
      { pause: 1200 },
      { type: "add a doc comment to Cart::total explaining how discounts are applied" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { speed: 1 },
      { pause: 1500 },
      { type: "/diff" },
      { pause: 400 },
      { key: "Enter" },
      { pause: 3500 },
      { press: ["s"] },
      { pause: 2500 },
      { press: ["q"] },
      { pause: 1000 },
    ],
  },

  /** Vim across the prompt and a long transcript: type, jump up to the transcript, yank a word, paste it into the prompt, edit. */
  vim: {
    vim: true,
    cursor: true,
    mock: true,
    cols: 110,
    rows: 28,
    from: /─ ● done/,
    steps: [
      { pause: 1200 },
      { type: "give me a quick tour of this project" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 1500 },
      { type: "which function applies the" },
      { pause: 700 },
      { press: ["Escape"], gap: 700 },
      // Jump into the transcript, up to the top, down a paragraph at a time, then search for the word.
      { press: ["C-w", "k"], gap: 250 },
      { pause: 800 },
      { press: ["g", "g"], gap: 450 },
      { pause: 900 },
      { press: ["}", "}"], gap: 800 },
      { pause: 600 },
      { press: ["/"], gap: 400 },
      { type: "apply_discount" },
      { pause: 500 },
      { key: "Enter" },
      { pause: 1000 },
      { pause: 700 },
      { press: ["y", "i", "w"], gap: 450 },
      { pause: 1000 },
      // Back to the prompt: paste the word at the end, then change the first one.
      { press: ["C-c"], gap: 800 },
      { press: ["A"], gap: 450 },
      { type: " " },
      { press: ["Escape", "p"], gap: 600 },
      { pause: 900 },
      { press: ["0", "c", "w"], gap: 450 },
      { type: "what" },
      { press: ["Escape", "$", "a"], gap: 450 },
      { type: "?" },
      { press: ["Escape"], gap: 700 },
      { pause: 1500 },
    ],
  },

  /** Run the command registered by the hello plugin. */
  plugin: {
    mock: true,
    fromSubmit: true,
    promptMs: 150,
    plugins: { hello: helloPlugin },
    steps: [
      { pause: 1200 },
      { type: "explain how apply_discount works" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 1200 },
      { type: "/hel" },
      { pause: 1500 },
      { type: "lo smelt" },
      { pause: 700 },
      { key: "Enter" },
      { pause: 2500 },
      { type: "/hello" },
      { pause: 700 },
      { key: "Enter" },
      { pause: 2500 },
    ],
  },

  /** Roll the conversation back to an earlier turn with Esc Esc. */
  rewind: {
    mock: true,
    fromSubmit: true,
    rows: 30,
    steps: [
      { pause: 1200 },
      { type: "explain how apply_discount works" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 800 },
      { type: "how should it handle the rounding?" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 800 },
      { type: "now update the docs" },
      { pause: 400 },
      { key: "Enter" },
      { until: /─ ● done/ },
      { pause: 1200 },
      { press: ["Escape", "Escape"], gap: 180 },
      { pause: 1800 },
      { press: ["Up", "Up"], gap: 1100 },
      { pause: 1000 },
      { key: "Enter" },
      { pause: 3000 },
    ],
  },

  /** Queue messages while the agent works, promote the queue, then interrupt. */
  queue: {
    fromSubmit: true,
    steps: [
      { pause: 1200 },
      { type: "run the test suite and walk me through any failures" },
      { pause: 400 },
      { key: "Enter" },
      { until: /working/ },
      { pause: 2500 },
      { type: "after that, check the pricing module for edge cases" },
      { pause: 300 },
      { key: "Enter" },
      { pause: 1500 },
      { type: "then summarize everything in one sentence" },
      { pause: 300 },
      { key: "Enter" },
      { pause: 2200 },
      { press: ["Enter"], gap: 500 },
      { pause: 2200 },
      { press: ["Enter"], gap: 500 },
      { pause: 1500 },
      { until: /─ ● done/ },
      { pause: 2000 },
    ],
  },
};
