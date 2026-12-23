// Indexes the built pages for the search box, one index per version.
import type { AstroIntegration } from "astro";
import { fileURLToPath } from "node:url";
import { close, createIndex } from "pagefind";
import { SITE_PAGES } from "./pages";
import { versions } from "./versions";

export function search(): AstroIntegration {
  return {
    name: "search",
    hooks: {
      "astro:build:done": async ({ dir, logger }) => {
        const site = fileURLToPath(dir);
        const shared = Object.values(SITE_PAGES).filter((path) => path !== "/");
        for (const { name } of versions) {
          const { index } = await createIndex({ writePlayground: false } as object);
          if (!index) throw new Error("Pagefind did not start");
          for (const path of [`/${name}/`, ...shared]) {
            const { errors } = await index.addDirectory({ path: site, glob: `${path.slice(1)}**/*.html` });
            if (errors.length) throw new Error(errors.join("\n"));
          }
          await index.writeFiles({ outputPath: `${site}/${name}/pagefind` });
        }
        await close();
        logger.info(`indexed ${versions.length} versions`);
      },
    },
  };
}
