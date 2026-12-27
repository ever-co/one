import { definePlugin } from "@ever-one/plugin-sdk";
import ShieldCheck from "lucide-solid/icons/shield-check";
import { lazy } from "solid-js";
import { isStaff } from "./staff";

/**
 * Staff tools at `/admin`, behind a TOTP step-up. The nav item shows only to staff; anyone else
 * reaching the URL sees the same "Page not found" as for any unknown page.
 */
export default definePlugin({
  id: "admin",
  name: "Admin",
  routes: [{ path: "/admin", component: lazy(() => import("./pages/admin")) }],
  nav: [
    {
      label: "Staff admin",
      href: "/admin",
      icon: ShieldCheck,
      group: "team",
      order: 990,
      when: isStaff,
    },
  ],
});
