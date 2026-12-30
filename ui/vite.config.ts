import { svelte } from "@sveltejs/vite-plugin-svelte";
import { defineConfig, type Plugin } from "vite";

// The backend of `make run-dev`.
const backend = "http://127.0.0.1:8080";

/**
 * Serves the pages under `/admin/` and `/usage/` as the server does, so that their relative
 * requests reach the right API.
 */
const pages: Plugin = {
  name: "pages",
  configureServer(server) {
    server.middlewares.use((request, _, next) => {
      const [, page, rest] =
        request.url?.match(/^\/(admin|usage)\/(?!api\/)(.*)$/) ?? [];
      if (page) {
        const file = page === "admin" ? "index.html" : "usage.html";
        request.url = `/${rest === "" || rest!.startsWith("?") ? file + rest : rest}`;
      }
      next();
    });
  },
};

export default defineConfig({
  plugins: [svelte(), pages],
  // Relative, so that the pages also work below a base path.
  base: "./",
  build: {
    // The content security policy of the server does not allow data: URLs.
    assetsInlineLimit: 0,
    rolldownOptions: {
      input: ["index.html", "usage.html"],
    },
  },
  server: {
    // The pages are under /admin/ and /usage/ on the server, and so are their APIs.
    proxy: {
      "/admin/api": backend,
      "/usage/api": backend,
      "/docs": backend,
    },
  },
});
