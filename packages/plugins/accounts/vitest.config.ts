import solid from "vite-plugin-solid";
import { defineConfig } from "vitest/config";

// Tests run in happy-dom like the kit's (the accessibility test in jsdom, as the kit's own). The
// kit and the Solid component libraries it uses ship JSX, so they are transformed here.
export default defineConfig({
  plugins: [solid({ hot: false })],
  test: {
    environment: "happy-dom",
    server: { deps: { inline: [/@kobalte\//, /@corvu\//, /solid-/, /lucide-solid/] } },
  },
  resolve: { conditions: ["development", "browser"] },
});
