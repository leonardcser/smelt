// The recordings and images of each version.
import type { APIRoute, GetStaticPaths } from "astro";
import { globSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { folder } from "../../../docs/pages";
import { versions, type Version } from "../../../docs/versions";

const TYPES: Record<string, string> = { json: "application/json", svg: "image/svg+xml", webp: "image/webp" };
const PATTERN = `**/*.{${Object.keys(TYPES)}}`;

export const getStaticPaths = (() =>
  versions.flatMap((version) =>
    globSync(PATTERN, { cwd: join(folder(version), "assets") }).map((file) => ({
      params: { version: version.name, file },
      props: { version },
    })),
  )) satisfies GetStaticPaths;

export const GET: APIRoute<{ version: Version }> = ({ params, props }) => {
  const body = readFileSync(join(folder(props.version), "assets", params.file!));
  return new Response(body, { headers: { "Content-Type": TYPES[params.file!.split(".").at(-1)!] } });
};
