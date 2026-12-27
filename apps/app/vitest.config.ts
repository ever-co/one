import solid from "vite-plugin-solid";
import { defineConfig } from "vitest/config";

// Separate from vite.config.ts: vite-plugin-solid defaults vitest to jsdom, which the app does
// not depend on. Tests run in happy-dom like the kit packages.
export default defineConfig({
  plugins: [solid({ hot: false })],
  test: {
    environment: "happy-dom",
    passWithNoTests: true,
    // Solid component libraries ship JSX: transform them here (the kit's own tests get this from
    // their direct dependencies; the app reaches them through the plugins).
    server: { deps: { inline: [/@kobalte\//, /@corvu\//, /solid-/, /lucide-solid/] } },
  },
  resolve: { conditions: ["development", "browser"] },
});
