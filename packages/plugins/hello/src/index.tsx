import { definePlugin } from "@ever-one/plugin-sdk";
import Hand from "lucide-solid/icons/hand";
import { lazy } from "solid-js";

/** A development build (Vite sets it; a production bundle has it false). */
const development = Boolean((import.meta as { env?: { DEV?: boolean } }).env?.DEV);

/**
 * The reference plugin: the smallest complete one, for people writing plugins. Its page stays
 * routed everywhere; its navigation entry shows only in a development build, so the product's
 * navigation holds product pages.
 */
export default definePlugin({
  id: "hello",
  name: "Hello",
  routes: [{ path: "/hello", component: lazy(() => import("./pages/hello")) }],
  nav: [
    {
      label: "Hello",
      href: "/hello",
      icon: Hand,
      group: "workspace",
      section: "development",
      order: 900,
      when: () => development,
    },
  ],
});
