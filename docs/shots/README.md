# Docs terminal replays and the README demo GIF

Records the terminal sessions embedded in the docs by driving a real `smelt` binary in tmux.
Each one is written as a replay (`docs/docs/assets/replays/*.json`) that
`docs/web/src/scripts/replay.js` plays back as real text, in both color schemes. The README
cannot run the player, so the `demo` scene is also rendered to `assets/demo.gif` by that same
player, frame by frame, in headless Chromium.

| Output                                                    | Source                         | Provider                                                                                                                                   |
| --------------------------------------------------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `replays/{prompt,approval}.json` (one frame each)         | `stills` in `src/scenes.ts`    | Scripted mock (deterministic, offline)                                                                                                     |
| `replays/<scene>.json`, plus `assets/demo.gif` for `demo` | same-named entries in `scenes` | Live `codex/gpt-6-luna` (`plugin`, `files`, `contents`, `context`, `graphics`, `vim`, `rewind` and the theme scenes use the scripted mock) |

## Run

```bash
cargo build                      # newest of target/{release-fast,release,debug}, or set SMELT_BIN
cd docs/shots
bun install
bunx playwright-core install chromium   # once, for the README GIF; or set CHROME_PATH
bun run stills                   # the one-frame replays
bun run record                   # every scene, real agent and live model
bun run record queue vim         # only the named scenes
bun test src/session.test.ts     # offline screen-wait regressions
bun run record -- --cached       # re-render the last recordings, no model calls
bun run all
```

## Social card preview

```bash
cd docs/shots
bun src/social.ts                                # homepage title
bun src/social.ts 'Themes and keymaps' Customize   # custom title and section
bun test src/social.test.ts
```

Writes a 1200 x 630 preview to `.cache/social/card.png`, in the website's fonts
and colors. Titles shrink to at most two lines.
To publish the default card, run without arguments, then copy the PNG to
`../web/public/social-card.png`. All pages share that checked-in image;
normal docs builds do not need Bun or Chromium.

## Plugin gallery

The gallery page (`docs/docs/gallery/index.md`) shows the plugins in `gallery/`, each recorded in
its own smelt at 60x26, in the default theme, over the same small scripted fix. `src/gallery.ts` lists them, with their section and how each is set off (a command, the
mouse, the terminal losing focus), and writes `replays/gallery/<slug>.json`, every card's poster in
`replays/gallery/stills.json` and the cards in `assets/gallery.json`.

```bash
bun run gallery                  # every plugin
bun run gallery -- scratch snake # only these, then the posters and the cards
bun run gallery -- --index       # only the posters and the cards
```

`SHOTS_SLOT=<n>` gives a run its own home, project and tmux server, so several record at once.

## Homepage

`bun src/home.ts` records the homepage's sessions into `replays/home/`, and the docs use some of
them too. Each one opens on what it shows and lasts under 10 s. The camera zooms in only where
someone types or moves the cursor. Name sessions to record only those, and give each run its own
`SHOTS_SLOT` to record several at once. Record `window`, `demo` and `queue` without one: they show the
project's path, which a slot changes.

Requirements: `bun`, `tmux`, `ffmpeg`, a Rust toolchain. The `files` scene also needs `nvim`.

## Notes

- Live scenes reuse your `smelt auth` login for `codex`. They run in yolo mode with medium
  reasoning effort and pin the model, against a throwaway state dir, so nothing
  lands in your session history or remembered state.
- The project is a throwaway fixture at `/tmp/shots/timer`: a real
  Rust crate, a countdown timer that shows 65 seconds as `1:5`, so `cargo test` compiles and streams for real.
  It needs a Rust toolchain.
  A scene's `projectFiles` copies more files in from `fixtures/`, like the `graphics` scene's plot.
  `bun src/plot.ts` draws that plot.
- The build identity is blanked in captures. Clocks are pinned to a fixed time by the generated `init.lua`.
- To add a still, append a `{ shot: "name", rows: N }` step to `stills` in `src/scenes.ts`.
  To embed any replay in a page:
  `<figure class="term" data-replay="../../assets/replays/name.json" aria-label="..." markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>`
- Recordings are cached in `.cache/frames/`, so `--cached` only re-renders.
- Unless a scene is `realtime`, stretches with no typing nearby (boot, model thinking, tool runs) are sped up 3x
  and the last screen is held for 2 s; see `IDLE_SPEEDUP` in `src/main.ts`.
- Use `{ wait: /screen text/ }` to check a screen transition, including an already-visible match.
  Unlike `until`, it does not approve dialogs. `pause` sets viewing time, not readiness.
- `vim: true` enables vim mode.
- Besides keys, a scene can `paste` text (bracketed paste), `drag` a screen line with the left button
  held (a window's title, a divider, or text to select), `glide` the pointer there first, and turn the mouse `wheel`.
- Every scene overlays the commands it presses as keycaps in the frame below the terminal
  (`keys: false` turns it off). Text typed into the prompt and anything pressed in vim's insert
  mode is left out. The gallery and the README GIF hide the overlay.
- `kitty: true` (the `graphics` scene) attaches a client to the tmux session, as Ghostty,
  that answers smelt's Kitty graphics probes through passthrough and keeps the images smelt sends. The replay stores
  them under `img`, and `replay.js` draws them over their Unicode placeholder cells.
  The light scheme inverts them like text, so give a plot a transparent background.
- Each scene is recorded once in the dark scheme; the player derives the light one by flipping
  the lightness of every color.
