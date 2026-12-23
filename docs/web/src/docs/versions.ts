// The versions of the docs: main, from the working tree, and every release,
// from its tag. This site renders them all, each from its own Markdown.
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, renameSync, rmSync } from "node:fs";
import { join, resolve } from "node:path";

const REPO = resolve("../..");
const CHECKOUTS = resolve(".versions");
/** The first release whose docs we publish. */
const FIRST = [0, 6, 0];
/** What the docs read from a release. */
const TREES = ["docs", "runtime/lua/smelt/plugins"];

export interface Version {
  /** Its folder on the site: `latest`, `main` or a tag. */
  name: string;
  /** The Git ref its files are at. */
  ref: string;
  label: string;
  /** Where its files are. */
  root: string;
}

function tags(): string[] {
  const all = execFileSync("git", ["tag", "--list", "v*", "--sort=-v:refname"], { cwd: REPO, encoding: "utf8" });
  return all.split("\n").filter((tag) => {
    const parts = /^v(\d+)\.(\d+)\.(\d+)$/.exec(tag)?.slice(1).map(Number);
    if (!parts) return false;
    const at = parts.findIndex((part, i) => part !== FIRST[i]);
    return at < 0 || parts[at] > FIRST[at];
  });
}

/** The files of `tag`, taken out of Git once. */
function checkout(tag: string): string {
  const root = join(CHECKOUTS, tag);
  if (!existsSync(root)) {
    const part = `${root}.part`;
    rmSync(part, { recursive: true, force: true });
    mkdirSync(part, { recursive: true });
    const archive = execFileSync("git", ["archive", tag, ...TREES], { cwd: REPO, maxBuffer: 2 ** 30 });
    execFileSync("tar", ["-x", "-C", part], { input: archive });
    renameSync(part, root);
  }
  return root;
}

const main: Version = { name: "main", ref: "main", label: "main (unreleased)", root: REPO };
const releases = tags().map((tag) => ({ name: tag, ref: tag, label: tag, root: checkout(tag) }));

/** What the picker offers, newest first. */
export const published: Version[] = [main, ...releases];
/** The newest release under the address that always holds it, or main in a checkout without tags. */
export const home: Version = releases.length
  ? { ...releases[0], name: "latest", label: `${releases[0].label} (latest)` }
  : { ...main, name: "latest" };
export const versions: Version[] = [home, ...published];
