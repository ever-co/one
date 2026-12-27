import solid from "vite-plugin-solid";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [solid({ hot: false })],
  test: {
    environment: "happy-dom",
    // The UI kit's Solid dependencies ship JSX; compile them rather than load them as-is.
    server: {
      deps: { inline: [/@kobalte\//, /@corvu\//, /solid-presence/, /solid-prevent-scroll/] },
    },
  },
  resolve: { conditions: ["development", "browser"] },
});
