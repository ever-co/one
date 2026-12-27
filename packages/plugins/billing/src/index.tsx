import { definePlugin, redirectTo } from "@ever-one/plugin-sdk";
import CreditCard from "lucide-solid/icons/credit-card";
import { lazy } from "solid-js";
import { BuilderHeartbeat } from "./heartbeat";

/**
 * Billing: the team's plan, metered time, spend cap and credit, through the payments provider;
 * and the builder heartbeat that meters active builder time (spec 013).
 */
export default definePlugin({
  id: "billing",
  name: "Billing",
  root: BuilderHeartbeat,
  routes: [
    { path: "/settings/billing", component: lazy(() => import("./pages/team-billing")) },
    { path: "/billing", component: redirectTo("/settings/billing") },
  ],
  nav: [
    {
      label: "Billing",
      href: "/settings/billing",
      icon: CreditCard,
      group: "team",
      order: 200,
      permission: "billing:read",
    },
  ],
  overviewCards: [
    {
      id: "spend",
      order: 50,
      permission: "billing:read",
      component: lazy(() => import("./overview-card")),
    },
  ],
  commands: () => [{ label: "Billing", hint: "Team", href: "/settings/billing" }],
});
