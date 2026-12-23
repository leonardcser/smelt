// The plugins in a version's gallery, which docs/shots/src/gallery.ts records.
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { room } from "./recording";
import type { Version } from "./versions";

export interface Plugin {
  slug: string;
  title: string;
  category: string;
  summary: string;
  detail?: string;
  command?: string;
  bundled?: boolean;
  /** Its path from the repo root. */
  source: string;
}
export interface Gallery {
  sections: { name: string; blurb: string }[];
  items: Plugin[];
}

const none: Gallery = { sections: [], items: [] };

export function gallery(version: Version): Gallery {
  const file = join(version.root, "docs/docs/assets/gallery.json");
  return existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : none;
}
export const code = (version: Version, plugin: Plugin) => {
  const file = join(version.root, plugin.source);
  return existsSync(file) ? readFileSync(file, "utf8") : undefined;
};
export const recording = (version: Version, slug: string) => `/${version.name}/assets/replays/gallery/${slug}.json`;
export const recordingRoom = (version: Version, slug: string) =>
  room(join(version.root, "docs/docs/assets/replays/gallery", `${slug}.json`));
export const pluginPage = (version: Version, plugin: Plugin) => `/${version.name}/gallery/${plugin.slug}/`;
