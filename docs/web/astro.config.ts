import svelte from "@astrojs/svelte";
import { defineConfig } from "astro/config";
import { fileURLToPath } from "node:url";
import { highlight } from "./src/docs/highlight.ts";
import { search } from "./src/docs/search.ts";
import { SITE } from "./src/site.ts";

const at = (path: string) => fileURLToPath(new URL(path, import.meta.url));

// Every page is HTML when it leaves here. Only the parts marked with a client
// directive, and the small scripts in src/scripts, run in the browser.
export default defineConfig({
  site: SITE,
  // Pages end in a slash and files do not. "always" would refuse the recordings in dev.
  trailingSlash: "ignore",
  // A page starts to load when someone points at its link.
  prefetch: { prefetchAll: true, defaultStrategy: "hover" },
  devToolbar: { enabled: false },
  integrations: [svelte(), search()],
  vite: {
    plugins: [highlight()],
    // The recordings and the logos come from the docs next door.
    server: { fs: { allow: [at("..")] } },
    build: {
      // The fonts of nearly all text travel in the stylesheet, so no text is
      // drawn before they are here. Small styles and scripts come with the page.
      assetsInlineLimit: (file, content) =>
        /\/src\/fonts\/(funnel|jetbrains)/.test(file) ||
        (/\.(css|js|ts|astro)$/.test(file.split("?")[0]) && content.length < 4096),
      // The first with light-dark(). For older ones it would be rewritten to
      // follow the system alone, and the button that switches the colors would
      // do nothing.
      cssTarget: ["chrome123", "firefox120", "safari17.5"],
    },
  },
});
