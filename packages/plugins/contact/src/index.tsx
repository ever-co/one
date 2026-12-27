import { definePlugin } from "@ever-one/plugin-sdk";
import { lazy } from "solid-js";

/**
 * Contact sales: `/contact?reason=` (billing's Enterprise plan links here). No nav item. Nothing
 * here imports the form's rules, so they ship with the page alone.
 */
export default definePlugin({
  id: "contact",
  name: "Contact",
  routes: [{ path: "/contact", component: lazy(() => import("./pages/contact")) }],
  commands: () => [{ label: "Contact sales", hint: "Billing", href: "/contact?reason=Enterprise" }],
});
