import solid from "vite-plugin-solid";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [solid({ hot: false })],
  test: {
    environment: "happy-dom",
    // The router and the kit's component libraries ship JSX: transform them here.
    server: {
      deps: {
        inline: [/@solidjs\/router/, /@kobalte\//, /@corvu\//, /solid-(?!js)/, /lucide-solid/],
      },
    },
  },
  // One Solid for the component, the kit and the SDK (reactivity does not cross copies).
  resolve: { conditions: ["development", "browser"], dedupe: ["solid-js"] },
});
