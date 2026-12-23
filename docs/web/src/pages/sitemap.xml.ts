// The site's own pages and the newest release's docs. Other versions point there.
import type { APIRoute } from "astro";
import { gallery, pluginPage } from "../docs/gallery";
import { address, files, SITE_PAGES } from "../docs/pages";
import { home } from "../docs/versions";
import { links, SITE } from "../site";

export const GET: APIRoute = () => {
  const paths = [
    ...Object.values(SITE_PAGES),
    links.about,
    ...[...files(home)].map((file) => address(home, file)),
    ...gallery(home).items.map((plugin) => pluginPage(home, plugin)),
  ];
  const urls = paths.map((path) => `  <url><loc>${new URL(path, SITE)}</loc></url>`);
  return new Response(
    `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls.join("\n")}\n</urlset>\n`,
  );
};
