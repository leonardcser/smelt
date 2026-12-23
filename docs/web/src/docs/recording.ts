// The room a recording takes on a page, so the page can keep it from the start.
import { readFileSync } from "node:fs";

interface Recording {
  cols: number;
  rows: number;
  frames: { k?: string[] }[];
}
const known = new Map<string, { class: string; style: string }>();

/** The class and style of the figure for the recording at `path`. */
export function room(path: string) {
  let found = known.get(path);
  if (!found) {
    const { cols, rows, frames } = JSON.parse(readFileSync(path, "utf8")) as Recording;
    const keys = frames.some((frame) => frame.k?.length);
    found = { class: keys ? "term term--keys" : "term", style: `--cols: ${cols}; --rows: ${rows}` };
    known.set(path, found);
  }
  return found;
}
