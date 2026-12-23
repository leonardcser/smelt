// The recordings that docs/web/src/scripts/replay.js plays.
import type { Frame, KeyEvent, PointerEvent } from "./session";

type Line = string | null;
type Cell = [x: number, y: number];
/** Its frames hold only the lines that changed, `p`, the mouse pointer's cell, when it moved, and
 * `k`, the keys to show over it. `c` is the cell smelt's cursor went to, or null when it left.
 * `scheme` says the colors are made for a light terminal, `s` that those of one frame are. */
export type Replay = {
  cols: number;
  rows: number;
  scheme?: "light";
  frames: { ms: number; l: Line[]; p?: Cell; k?: string[]; c?: Cell | null; s?: "light" }[];
};

export const plain = (ansi: string) => ansi.replace(/\x1b\[[0-9;:]*m/g, "");

/** How long a keystroke stays on the overlay, and how many keycaps it holds. */
const KEY_LINGER_MS = 1400;
const KEY_MAX = 8;

/** What the mouse does, which its pointer shows. */
const MOUSE = /^(drag|glide|scroll|hover \d+)$/;

/** The keycaps to show at a time. Text typed into the prompt, and anything pressed in vim's insert
 * mode, is plain typing, so only commands show; Esc leaves insert mode. */
export function keycaps(keylog: KeyEvent[], frames: Frame[]) {
  const inserting = (at: number) => /INSERT/.test(plain(frames.findLast((f) => f.at <= at)?.ansi ?? ""));
  const shown = keylog.filter((k) => !k.typed && !MOUSE.test(k.label) && (k.label === "esc" || !inserting(k.at)));
  return (at: number) => shown.filter((k) => k.at <= at && k.at > at - KEY_LINGER_MS).slice(-KEY_MAX).map((k) => k.label);
}

/** The cell of the cursor, which smelt paints black on white. */
export function cursorAt(lines: string[]): Cell | null {
  for (const [y, line] of lines.entries()) {
    let x = 0, fg = "", bg = "";
    for (const [, params, text] of line.matchAll(/(?:\x1b\[([0-9;:]*)m)?([^\x1b]*)/g)) {
      if (params !== undefined) {
        if (/^0?$/.test(params)) fg = bg = "";
        fg = params.match(/(?:^|;)(38;5;\d+|38;2;\d+;\d+;\d+|39)(?:;|$)/)?.[1] ?? fg;
        bg = params.match(/(?:^|;)(48;5;\d+|48;2;\d+;\d+;\d+|49)(?:;|$)/)?.[1] ?? bg;
      }
      const width = Bun.stringWidth(text);
      if (width && fg === "38;5;0" && bg === "48;5;15") return [x, y];
      x += width;
    }
  }
  return null;
}

/** The last screen of a recording, before it loops. */
const HOLD_MS = 1000;

/** Packs the screens of a run, with its `keys` over them, and where its `cursor` is. With `turns`, a run that turns light part way is marked as it does. */
export function pack(
  screens: Frame[],
  opts: { cols: number; rows: number; pointer?: PointerEvent[]; turns?: boolean; keys?: (at: number) => string[]; cursor?: boolean },
): Replay {
  const replay: Replay = { cols: opts.cols, rows: opts.rows, frames: [] };
  let prev: string[] = [];
  let shown = "";
  let pressed = "";
  let on: string | undefined;
  /** The pointer's cell at `at`, once the mouse has moved. */
  const pointerAt = (at: number) => opts.pointer?.findLast((e) => e.at <= at);
  for (const [i, f] of screens.entries()) {
    const ms = i + 1 < screens.length ? screens[i + 1].at - f.at : HOLD_MS;
    const at = pointerAt(f.at);
    const cell = at ? `${at.x},${at.y}` : "";
    const keys = opts.keys?.(f.at) ?? [];
    if (i && f.ansi === screens[i - 1].ansi && cell === shown && keys.join() === pressed) {
      replay.frames.at(-1)!.ms += ms;
      continue;
    }
    const lines = f.ansi.replace(/\n$/, "").split("\n");
    const cursor = opts.cursor ? cursorAt(lines) : null;
    replay.frames.push({
      ms,
      l: lines.map((line, j) => (line === prev[j] ? null : line)),
      ...(at && cell !== shown ? { p: [at.x, at.y] } : {}),
      ...(keys.length ? { k: keys } : {}),
      ...(opts.cursor && `${cursor}` !== on ? { c: cursor } : {}),
      ...(opts.turns && isLight(lines) ? { s: "light" } : {}),
    });
    prev = lines;
    shown = cell;
    on = `${cursor}`;
    pressed = keys.join();
  }
  return replay;
}

/** The whole screen at frame `at`, each frame holding only the lines that changed. */
export function screen(r: Replay, at: number): string[] {
  const lines: string[] = [];
  for (const f of r.frames.slice(0, at + 1)) {
    lines.length = Math.min(lines.length, f.l.length);
    f.l.forEach((l, i) => {
      if (l !== null) lines[i] = l;
    });
  }
  return Array.from({ length: r.rows }, (_, i) => lines[i] ?? "");
}

/** Whether most of a screen's cells sit on a light background, as a light theme paints them on a
 * dark terminal. A cell with no background of its own is the terminal's, which is dark. */
export function isLight(lines: string[]): boolean {
  let light = 0, cells = 0;
  for (const line of lines) {
    let bright = false;
    for (const [, params, text] of line.matchAll(/(?:\x1b\[([0-9;:]*)m)?([^\x1b]*)/g)) {
      if (params !== undefined) {
        const rgb = params.match(/(?:^|;)48;2;(\d+);(\d+);(\d+)/);
        if (rgb) {
          const [r, g, b] = rgb.slice(1).map(Number);
          bright = 0.2126 * r + 0.7152 * g + 0.0722 * b > 140;
        } else if (/(?:^|;)(0|49)?$|(?:^|;)(0|49);|(?:^|;)48;5;/.test(params)) {
          bright = false;
        }
      }
      const n = [...text].length;
      cells += n;
      if (bright) light += n;
    }
  }
  return light * 2 > cells;
}
