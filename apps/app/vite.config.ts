import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import tailwindcss from "@tailwindcss/vite";
import { defineConfig, type Plugin } from "vite";
import solid from "vite-plugin-solid";

const require = createRequire(import.meta.url);

/**
 * `virtual:one-plugins` — imports ONLY the frontend plugins listed in one.plugins.json. A plugin
 * not listed is never imported, so it ships zero bytes (constitution I).
 */
function onePlugins(): Plugin {
  const id = "virtual:one-plugins";
  const resolved = `\0${id}`;
  return {
    name: "one-plugins",
    resolveId(source) {
      return source === id ? resolved : undefined;
    },
    load(source) {
      if (source !== resolved) return undefined;
      const list = (
        JSON.parse(readFileSync(new URL("./one.plugins.json", import.meta.url), "utf8")) as {
          plugins: string[];
        }
      ).plugins;
      const imports = list.map((name, i) => `import p${i} from ${JSON.stringify(name)};`);
      return `${imports.join("\n")}\nexport default [${list.map((_, i) => `p${i}`).join(", ")}];\n`;
    },
  };
}

/** Serves the theme's pre-paint script as /theme-init.js (CSP forbids inline scripts). */
function themeInit(): Plugin {
  const source = () => readFileSync(require.resolve("@ever-one/theme/init.js"), "utf8");
  return {
    name: "one-theme-init",
    configureServer(server) {
      server.middlewares.use("/theme-init.js", (_req, res) => {
        res.setHeader("content-type", "text/javascript");
        res.end(source());
      });
    },
    generateBundle() {
      this.emitFile({ type: "asset", fileName: "theme-init.js", source: source() });
    },
  };
}

export default defineConfig({
  plugins: [onePlugins(), themeInit(), solid(), tailwindcss()],
  server: {
    port: 5173,
    proxy: {
      "/v1": "http://127.0.0.1:8970",
      "/rt": { target: "http://127.0.0.1:8970", ws: true },
      "/healthz": "http://127.0.0.1:8970",
    },
  },
  build: {
    target: "es2022",
    cssCodeSplit: true,
    sourcemap: false,
  },
});
