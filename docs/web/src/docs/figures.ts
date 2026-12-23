// Two figures the docs write as code blocks, so they also read well as plain text.
import { File, Folder } from "@lucide/svelte";
import { render } from "svelte/server";

type Prose = (text: string) => string;

const icon = (Icon: typeof File) => render(Icon, { props: { size: 16, "aria-hidden": "true" } }).body;
const file = icon(File);
const folder = icon(Folder);

/** A folder's files: an indented name on each line, and what it is for after two spaces or more. */
function tree(source: string, _title: string, prose: Prose): string {
  const entries = source
    .trimEnd()
    .split("\n")
    .map((line) => {
      const [, indent, name, about] = /^( *)(.+?)(?: {2,}(.*))?$/.exec(line)!;
      return { depth: indent.length / 2, name, about };
    });
  const width = Math.max(0, ...entries.filter(({ about }) => about).map(({ depth, name }) => depth * 3 + name.length));
  let depth = -1;
  let html = "";
  for (const entry of entries) {
    if (entry.depth > depth) html += "<ul>".repeat(entry.depth - depth);
    else html += "</li>" + "</ul></li>".repeat(depth - entry.depth);
    depth = entry.depth;
    const mark = entry.name.endsWith("/") ? folder : file;
    html += `<li><div style="--depth: ${depth}"><span>${mark}<code>${prose(entry.name)}</code></span>`;
    html += `${entry.about ? `<span class="about">${prose(entry.about)}</span>` : ""}</div>`;
  }
  html += "</li></ul>".repeat(depth + 1);
  return `<div class="tree" style="--names: ${width}">${html}</div>\n`;
}

/** A diagram of blocks: each line is a row, `|` splits it, `name: note` adds a note, and `!` marks
 * the one that matters. The text after `blocks` says what it shows. */
function blocks(source: string, title: string, prose: Prose): string {
  const rows = source
    .trim()
    .split("\n")
    .map((line) => {
      const cells = line.split("|").map((cell) => {
        const [, mark, name, note] = /^\s*(!?)\s*(.+?)(?:: (.+?))?\s*$/.exec(cell)!;
        return `<div${mark && ' class="main"'}><strong>${prose(name)}</strong>${note ? ` <span>${prose(note)}</span>` : ""}</div>`;
      });
      return `<div class="row">${cells.join("")}</div>`;
    });
  return `<figure class="blocks">${rows.join("")}<figcaption>${prose(title)}</figcaption></figure>\n`;
}

export const figures: Record<string, ((source: string, title: string, prose: Prose) => string) | undefined> = {
  tree,
  blocks,
};
