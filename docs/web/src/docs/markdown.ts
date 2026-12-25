// Turns a docs page into HTML. On top of CommonMark it reads the few extras the
// pages use: `===` tabs, `!!!` notes, `???` folded notes, `--8<--` files in code
// blocks, `tree` and `blocks` figures and classes on images.
import { existsSync, readFileSync } from "node:fs";
import { join, posix } from "node:path";
import MarkdownIt, { type StateBlock, type StateInline, type Token } from "markdown-it";
import { figures } from "./figures";
import { colored } from "./highlight";
import { tabIcon } from "./icons";
import { resolveLink, type Page } from "./pages";
import { room } from "./recording";
import type { Version } from "./versions";

export interface Heading {
  depth: number;
  id: string;
  text: string;
}
export interface Rendered {
  html: string;
  headings: Heading[];
}
/** What the rules know about the page they render. */
type Env = {
  /** Whose pages it links to. */
  version: Version;
  page: Page;
  headings: Heading[];
  ids: Set<string>;
  tabs: number;
};

const md = new MarkdownIt({ html: true, linkify: true });
const escape = md.utils.escapeHtml;

// ── tables: released docs do not escape a `|` in code, and have empty code ──

const CODE = /(?<!`)(`+)(?!`)(.+?)(?<!`)\1(?!`)/g;

md.core.ruler.after("normalize", "table_code", (state) => {
  let fenced = false;
  const lines = state.src.split("\n").map((line) => {
    if (/^\s*(```|~~~)/.test(line)) fenced = !fenced;
    if (fenced || !/^\s*\|/.test(line)) return line;
    return line.replace(/\| `` (?=\|)/g, "| - ").replace(CODE, (code) => code.replace(/(?<!\\)\|/g, "\\|"));
  });
  state.src = lines.join("\n");
});

// ── tabs and notes: a line that opens one, and its text indented below ──

const TAB = /^=== "(.+)"\s*$/;
const NOTE = /^(!!!|\?\?\?\+?) (\w+)(?: "(.*)")?\s*$/;

const lineAt = (state: StateBlock, line: number) =>
  state.src.slice(state.bMarks[line] + state.tShift[line], state.eMarks[line]);

/** The first line after `start` that is not indented below it. */
function bodyEnd(state: StateBlock, start: number, end: number): number {
  let next = start + 1;
  let last = next;
  for (; next < end; next++) {
    if (state.isEmpty(next)) continue;
    if (state.sCount[next] < state.blkIndent + 4) break;
    last = next + 1;
  }
  return last;
}

function indented(state: StateBlock, start: number, end: number) {
  const indent = state.blkIndent;
  const parent = state.parentType;
  const max = state.lineMax;
  state.blkIndent += 4;
  state.lineMax = end;
  state.md.block.tokenize(state, start + 1, end);
  state.blkIndent = indent;
  state.parentType = parent;
  state.lineMax = max;
}

function html(state: StateBlock, content: string) {
  state.push("html_block", "", 0).content = content;
}

md.block.ruler.before(
  "fence",
  "tabs",
  (state, start, end, silent) => {
    if (state.sCount[start] - state.blkIndent >= 4 || !TAB.test(lineAt(state, start))) return false;
    if (silent) return true;
    const env = state.env as Env;
    const group = `tabs-${++env.tabs}`;
    const tabs: { title: string; start: number; end: number }[] = [];
    let line = start;
    while (line < end) {
      const title = TAB.exec(lineAt(state, line))?.[1].replace(SHORTCODE, "");
      if (!title || state.sCount[line] !== state.blkIndent) break;
      const stop = bodyEnd(state, line, end);
      tabs.push({ title, start: line, end: stop });
      line = stop;
      while (line < end && state.isEmpty(line)) line++;
    }
    const buttons = tabs.map(({ title }, i) => {
      const id = `${group}-${i}`;
      return `<button type="button" role="tab" id="${id}-tab" aria-controls="${id}" aria-selected="${i === 0}" tabindex="${i && -1}">${tabIcon(title)}${escape(title)}</button>`;
    });
    html(state, `<div class="tabset" data-tabs><div class="tabs" role="tablist">${buttons.join("")}</div>`);
    tabs.forEach((tab, i) => {
      html(state, `<div role="tabpanel" id="${group}-${i}" aria-labelledby="${group}-${i}-tab"${i ? " hidden" : ""}>`);
      indented(state, tab.start, tab.end);
      html(state, "</div>");
    });
    html(state, "</div>\n");
    state.line = tabs.at(-1)!.end;
    return true;
  },
  { alt: ["paragraph", "list"] },
);

md.block.ruler.before(
  "fence",
  "note",
  (state, start, end, silent) => {
    if (state.sCount[start] - state.blkIndent >= 4) return false;
    const match = NOTE.exec(lineAt(state, start));
    if (!match) return false;
    if (silent) return true;
    const [, mark, kind, title = kind[0].toUpperCase() + kind.slice(1)] = match;
    const stop = bodyEnd(state, start, end);
    const heading = state.md.renderInline(title, state.env);
    if (mark === "!!!") html(state, `<aside class="note ${kind}"><p class="note-title">${heading}</p>`);
    else html(state, `<details class="fold"${mark.endsWith("+") ? " open" : ""}><summary>${heading}</summary>`);
    indented(state, start, stop);
    html(state, mark === "!!!" ? "</aside>\n" : "</details>\n");
    state.line = stop;
    return true;
  },
  { alt: ["paragraph", "list"] },
);

// ── inline extras ───────────────────────────────────────────────────

/** Icon shortcodes, such as `:lucide-cpu:`, decorate some links and tabs. We leave them out. */
const SHORTCODE = /^:(?:lucide|simple|brand|agent|fontawesome|octicons|material)-[a-z0-9-]+: ?/;
md.inline.ruler.before("emphasis", "icon", (state: StateInline, silent) => {
  if (state.src[state.pos] !== ":") return false;
  const match = SHORTCODE.exec(state.src.slice(state.pos));
  if (!match) return false;
  if (!silent) state.pos += match[0].length;
  else state.pos++;
  return true;
});
md.inline.ruler.before("icon", "classes", (state: StateInline, silent) => {
  if (state.src[state.pos] !== "{") return false;
  const match = /^\{ ?((?:\.[\w-]+ ?)+)\}/.exec(state.src.slice(state.pos));
  const last = state.tokens.at(-1);
  if (!match || silent || state.pending || (last?.type !== "image" && last?.type !== "link_close")) return false;
  const opener = last.type === "image" ? last : state.tokens.findLast((token) => token.type === "link_open")!;
  opener.attrJoin("class", match[1].trim().replaceAll(".", ""));
  state.pos += match[0].length;
  return true;
});

// ── headings, links and code ────────────────────────────────────────

/** Python-Markdown's ids, which years of links to these pages use. */
function anchor(text: string, ids: Set<string>): string {
  const base = text
    .normalize("NFKD")
    .replace(/[^\x00-\x7f]/g, "")
    .replace(/[^\w\s-]/g, "")
    .trim()
    .toLowerCase()
    .replace(/[-\s]+/g, "-");
  let id = base;
  for (let i = 1; ids.has(id) || !id; i++) id = `${base}_${i}`;
  ids.add(id);
  return id;
}

const plain = (tokens: Token[]): string =>
  tokens.map((token) => (token.type === "text" || token.type === "code_inline" ? token.content : "")).join("");

md.core.ruler.push("headings", (state) => {
  const env = state.env as Env;
  state.tokens.forEach((token, i) => {
    if (token.type !== "heading_open") return;
    const children = state.tokens[i + 1].children ?? [];
    for (const child of children) child.meta = { heading: true };
    const text = plain(children).trim();
    const id = anchor(text, env.ids);
    token.attrSet("id", id);
    env.headings.push({ depth: Number(token.tag[1]), id, text });
  });
});
md.renderer.rules.heading_close = (tokens, i) => {
  const id = tokens[i - 2].attrGet("id");
  const link = tokens[i].tag === "h1" ? "" : `<a class="anchor" href="#${id}" aria-label="Link to this section"></a>`;
  return `${link}</${tokens[i].tag}>\n`;
};

// A row that starts with a name in code can be linked to by that name, such as a setting. A
// section of the same name, or an earlier row, keeps it.
md.core.ruler.after("headings", "rows", (state) => {
  const { ids } = state.env as Env;
  state.tokens.forEach((row, i) => {
    if (row.type !== "tr_open" || state.tokens[i + 1].type !== "td_open") return;
    const [name] = state.tokens[i + 2].children ?? [];
    if (name?.type !== "code_inline" || !/^[a-z]\w*$/.test(name.content) || ids.has(name.content)) return;
    ids.add(name.content);
    row.attrSet("id", name.content);
  });
});

const missing = (env: Env, target: string) =>
  new Error(`${env.page.version.name}: ${env.page.file} links to ${target}, which does not exist`);

function href(env: Env, target: string): string {
  if (/^([a-z]+:|\/|#)/i.test(target)) return target;
  const [, path, rest] = /^([^#?]*)(.*)$/.exec(target)!;
  if (!path.endsWith(".md")) return asset(env, target);
  const url = resolveLink(env.version, env.page.file, path);
  if (url) return url + rest;
  // A released page stays as it was. Main must not break.
  if (env.page.version.ref === "main") throw missing(env, target);
  return "";
}

/** A file in the assets of the page's version, from docs/docs. Pages count `..` from their file or from their address. */
function place(env: Env, path: string): string {
  const places = [posix.join(posix.dirname(env.page.file), path), path.replace(/^(\.\.\/)+/, "")];
  const found = places.find((place) => existsSync(join(env.page.version.root, "docs/docs", place)));
  if (!found) throw missing(env, path);
  return found;
}
function asset(env: Env, target: string): string {
  const [, path, rest] = /^([^#?]*)(.*)$/.exec(target)!;
  return `/${env.page.version.name}/${place(env, path)}${rest}`;
}
/** Older releases leave out how much room their recordings take. */
function sized(env: Env, figure: string): string {
  const [, path] = /data-replay="([^"]+)"/.exec(figure) ?? [];
  if (!path || figure.includes("--cols")) return figure;
  const { class: name, style } = room(join(env.page.version.root, "docs/docs", place(env, path)));
  return figure.replace('class="term"', `class="${name}" style="${style}"`);
}

md.renderer.rules.link_open = (tokens, i, options, env, self) => {
  const to = href(env as Env, String(tokens[i].attrGet("href") ?? ""));
  if (to) tokens[i].attrSet("href", to);
  else tokens[i].attrs = [];
  return self.renderToken(tokens, i, options);
};
const image = md.renderer.rules.image!;
md.renderer.rules.image = (tokens, i, options, env, self) => {
  tokens[i].attrSet("src", href(env as Env, String(tokens[i].attrGet("src"))));
  tokens[i].attrSet("loading", "lazy");
  return image(tokens, i, options, env, self);
};
const raw = (content: string, env: Env) =>
  content
    .replace(/ markdown(="[^"]*")?(?=[ >])/g, "")
    .replace(/<figure class="term"[^>]*>/g, (figure) => sized(env, figure))
    .replace(/ (href|src|data-replay|data-items|data-base)="([^"]+)"/g, (_, name, to) => ` ${name}="${href(env, to)}"`);
md.renderer.rules.html_block = (tokens, i, _options, env) => raw(tokens[i].content, env as Env);
md.renderer.rules.html_inline = (tokens, i, _options, env) => raw(tokens[i].content, env as Env);

/** Where `--8<-- "name"` looks, from the root of a version. */
const SNIPPETS = ["docs/shots/plugins", "runtime/lua/smelt/plugins"];
function withFiles(code: string, env: Env): string {
  return code.replace(/^--8<-- "([^"]+)"$/gm, (_, name) => {
    const path = SNIPPETS.map((folder) => join(env.page.version.root, folder, name)).find(existsSync);
    if (!path) throw missing(env, name);
    return readFileSync(path, "utf8").trimEnd();
  });
}
export const codeBlock = (code: string, lang: string) =>
  `<div class="codeblock"><pre class="code" tabindex="0"><code>${colored(code, lang)}</code></pre></div>\n`;
md.renderer.rules.fence = (tokens, i, _options, env) => {
  const [, lang, title] = /^(\S*)\s*(.*)$/.exec(tokens[i].info.trim())!;
  const prose = (text: string) => md.renderInline(text, env);
  return figures[lang]?.(tokens[i].content, title, prose) ?? codeBlock(withFiles(tokens[i].content, env as Env), lang);
};
md.renderer.rules.code_block = (tokens, i) => codeBlock(tokens[i].content, "");

/** The longest word of code that is kept in one piece, short enough for a phone. */
const WHOLE = 20;
/** Code longer than this wraps in the first column of a table too, to leave room for the others. */
const LONG = 40;
/** Short words never split, so a flag stays whole. Long ones can also wrap after a `|` or a `_`. */
md.renderer.rules.code_inline = (tokens, i) => {
  const { content, meta } = tokens[i];
  // The names in headings are large. They wrap after a dot.
  if (meta?.heading) return `<code>${escape(content).replaceAll(".", ".<wbr>")}</code>`;
  if (content.length <= WHOLE && !/\s/.test(content)) return `<code class="whole">${escape(content)}</code>`;
  const words = content.split(/(\s+)/).map((word) => {
    if (word.length > WHOLE) return escape(word).replace(/[|_]/g, "$&<wbr>");
    return /\w-|-\w/.test(word) ? `<span class="whole">${escape(word)}</span>` : escape(word);
  });
  return `<code${content.length > LONG ? ' class="long"' : ""}>${words.join("")}</code>`;
};

md.renderer.rules.table_open = () => '<div class="table" tabindex="0"><table>';
md.renderer.rules.table_close = () => "</table></div>\n";

export function render(version: Version, page: Page): Rendered {
  const env: Env = { version, page, headings: [], ids: new Set(), tabs: 0 };
  return { html: md.render(page.body.replace(/<!--.*?-->/gs, ""), env), headings: env.headings };
}

/** A line of prose with `code` in it. */
export const inline = (text: string) => new MarkdownIt().renderInline(text);
