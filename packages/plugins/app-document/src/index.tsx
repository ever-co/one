import { definePlugin } from "@ever-one/plugin-sdk";
import KeyRound from "lucide-solid/icons/key-round";
import { lazy } from "solid-js";

export default definePlugin({
  id: "app-document",
  name: "App document",
  routes: [
    { path: "/settings/app-publishers", component: lazy(() => import("./pages/publishers")) },
  ],
  nav: [
    {
      label: "App publishers",
      href: "/settings/app-publishers",
      icon: KeyRound,
      group: "team",
      order: 895,
      permission: "app-document:read",
    },
  ],
});
