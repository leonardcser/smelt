// Code as colored HTML. It runs while building, so pages ship no highlighter.
import { readFile } from "node:fs/promises";
import { extname } from "node:path";
import { createHighlighter } from "shiki";
import type { Plugin } from "vite";

const LIGHT = "github-light-default";
const DARK = "monokai";
const LANGS = ["bash", "ini", "json", "lua", "markdown", "powershell", "rust", "toml", "yaml"];
const ALIASES: Record<string, string> = { conf: "ini", tmux: "bash", sh: "bash", rs: "rust" };

const shiki = await createHighlighter({ themes: [LIGHT, DARK], langs: LANGS });
// The releases share most of their code blocks.
const done = new Map<string, string>();

/** The colored runs of `code`, without a wrapper. */
export function colored(code: string, lang: string): string {
  const name = ALIASES[lang] ?? lang;
  const key = `${name}\n${code}`;
  let html = done.get(key);
  if (html === undefined) {
    html = shiki.codeToHtml(code.trimEnd(), {
      lang: LANGS.includes(name) ? name : "text",
      themes: { light: LIGHT, dark: DARK },
      defaultColor: "light-dark()",
      // Monokai's pink is a little too dark to read on our grounds.
      colorReplacements: { [DARK]: { "#f92672": "#ff5c93" } },
      structure: "inline",
    });
    done.set(key, html);
  }
  return html;
}

const QUERY = "?highlight";

/** `import html from "./file.lua?highlight"` gives the file as colored HTML. */
export function highlight(): Plugin {
  return {
    name: "highlight",
    enforce: "pre",
    async load(id) {
      if (!id.endsWith(QUERY)) return;
      const file = id.slice(0, -QUERY.length);
      this.addWatchFile(file);
      return `export default ${JSON.stringify(colored(await readFile(file, "utf8"), extname(file).slice(1)))}`;
    },
  };
}
