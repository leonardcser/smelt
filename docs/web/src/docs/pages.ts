// The Markdown pages of a version, their addresses and their place in the menu.
import { existsSync, globSync, readFileSync } from "node:fs";
import { join, posix } from "node:path";
import { parse as parseToml } from "smol-toml";
import { parse as parseYaml } from "yaml";
import { home, versions, type Version } from "./versions";

/** Pages about smelt today rather than one release. They come from main and live outside the versions. */
export const SITE_PAGES: Record<string, string> = {
  "index.md": "/",
  "guide/benchmarks.md": "/benchmarks/",
  "guide/design.md": "/how-smelt-works/",
};

export interface Page {
  /** Its path from the docs folder, such as `guide/prompts.md`. */
  file: string;
  title: string;
  description: string;
  body: string;
}
/** A link, or a named group of them. */
export type Entry = { title: string; file: string } | { title: string; entries: Entry[] };

const folder = (version: Version) => join(version.root, "docs/docs");

/** `customize/index.md` is `customize/`, `guide/prompts.md` is `guide/prompts/`. */
export const slug = (file: string) => file.replace(/(^|\/)index\.md$/, "$1").replace(/\.md$/, "/");
export const address = (version: Version, file: string) => SITE_PAGES[file] ?? `/${version.name}/${slug(file)}`;

const read = new Map<string, Page>();
export function page(version: Version, file: string): Page {
  const path = join(folder(version), file);
  // Main changes while someone writes.
  const known = version.ref === "main" ? undefined : read.get(path);
  if (known) return known;
  const [, front = "", body] = /^(?:---\n(.*?)\n---\n)?(.*)$/s.exec(readFileSync(path, "utf8"))!;
  const meta = (parseYaml(front) ?? {}) as { title?: string; description?: string };
  const heading = /^# (.+)$/m.exec(body)?.[1].replaceAll("`", "");
  const made = { file, title: meta.title ?? heading ?? file, description: meta.description ?? "", body };
  read.set(path, made);
  return made;
}

const listed = new Map<string, Set<string>>();
/** Every page of a version but the ones that live outside it. */
export function files(version: Version): Set<string> {
  let all = listed.get(version.name);
  if (!all) {
    const found = globSync("**/*.md", { cwd: folder(version) }).map((file) => file.replaceAll("\\", "/"));
    all = new Set(found.filter((file) => !(file in SITE_PAGES)).sort());
    listed.set(version.name, all);
  }
  return all;
}

type TomlEntry = string | Record<string, string | TomlEntry[]>;

/** The menu, from `docs/nav.toml`, then how smelt works. The other pages outside the versions are in
 * the header. Releases up to 0.11 keep their menu in `zensical.toml`, with those pages in it. */
export function menu(version: Version): Entry[] {
  const own = join(version.root, "docs/nav.toml");
  const { nav } = existsSync(own)
    ? parseToml(readFileSync(own, "utf8"))
    : // COMPAT(zensical-nav)
      (parseToml(readFileSync(join(version.root, "docs/zensical.toml"), "utf8")).project as { nav: unknown });
  const entry = (item: TomlEntry): Entry => {
    if (typeof item === "string") return { title: "Overview", file: item };
    const [[title, value]] = Object.entries(item);
    const name = title.replaceAll("`", "");
    return typeof value === "string" ? { title: name, file: value } : { title: name, entries: value.map(entry) };
  };
  const versioned = (item: Entry): Entry[] => {
    if ("file" in item) return item.file in SITE_PAGES ? [] : [item];
    const entries = item.entries.flatMap(versioned);
    return entries.length ? [{ ...item, entries }] : [];
  };
  const { file, title } = page(
    versions.find((v) => v.name === "main")!,
    "guide/design.md",
  );
  return [...(nav as TomlEntry[]).map(entry).flatMap(versioned), { title, file }];
}

export const flat = (entries: Entry[]): { title: string; file: string }[] =>
  entries.flatMap((item) => ("file" in item ? [item] : flat(item.entries)));

/** The same page in another version, or where that version's docs start. */
export function counterpart(version: Version, file: string): string {
  return address(version, files(version).has(file) ? file : "guide/getting-started.md");
}

/** Where search engines find this page: the newest release's copy, if it has one. */
export function canonical(version: Version, file: string): string {
  return address(files(home).has(file) ? home : version, file);
}

/** The address of `target`, a link in `from`, or undefined when nothing is there. */
export function resolveLink(version: Version, from: string, target: string): string | undefined {
  const file = posix.join(posix.dirname(from), target);
  if (file in SITE_PAGES) return SITE_PAGES[file];
  // Pages outside the versions come from main and can link to what the newest release lacks.
  const holder = [version, versions.at(1)!].find((v) => files(v).has(file));
  return holder && address(holder, file);
}

export { folder };
