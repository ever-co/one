import { definePlugin } from "@ever-one/plugin-sdk";
import ScanSearch from "lucide-solid/icons/scan-search";
import { lazy } from "solid-js";

// One lazy chunk for both addresses: only this definition sits in the shell's bundle.
const FoundPage = lazy(() => import("./pages/found"));

/**
 * Discovery and adoption in place (spec 080 / H59, decision 28): Infrastructure → Discovered, the
 * page "Found on <place>" with what a scan found there, grouped by what each thing is for, its map,
 * and adopting it where it runs without changing it; and the page of an adopted thing, a tab on
 * the resource page of every `adopted` resource (decision 22).
 */
export default definePlugin({
  id: "discovery",
  name: "Discovery",
  routes: [
    { path: "/discovery", component: FoundPage },
    { path: "/discovery/:kind/:id", component: FoundPage },
  ],
  nav: [
    {
      label: "Discovered",
      href: "/discovery",
      icon: ScanSearch,
      group: "workspace",
      section: "infrastructure",
      // After Servers (20): what was found on them.
      order: 25,
      permission: "discovery:read",
    },
  ],
  resourceTabs: [
    {
      // First on an adopted thing's page: where it runs and what to ask of it.
      id: "in-place",
      label: "In place",
      kinds: ["adopted"],
      order: 5,
      permission: "discovery:read",
      component: lazy(() => import("./adopted-tab")),
    },
  ],
  commands: () => [
    { label: "Scan a server", hint: "Discovered", href: "/discovery" },
    { label: "Discovered", hint: "Infrastructure", href: "/discovery" },
  ],
});
