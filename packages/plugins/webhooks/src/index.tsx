import { definePlugin, redirectTo } from "@ever-one/plugin-sdk";
import Webhook from "lucide-solid/icons/webhook";
import { lazy } from "solid-js";

/** Outgoing webhooks per team: Standard Webhooks signed, retried, with a delivery log. */
export default definePlugin({
  id: "webhooks",
  name: "Webhooks",
  routes: [
    { path: "/settings/webhooks", component: lazy(() => import("./pages/team-webhooks")) },
    { path: "/webhooks", component: redirectTo("/settings/webhooks") },
  ],
  nav: [
    {
      label: "Webhooks",
      href: "/settings/webhooks",
      icon: Webhook,
      group: "team",
      order: 280,
      permission: "webhooks:read",
    },
  ],
  commands: () => [{ label: "Webhooks", hint: "Team", href: "/settings/webhooks" }],
});
