import { definePlugin } from "@ever-one/plugin-sdk";
import KeyRound from "lucide-solid/icons/key-round";
import { lazy } from "solid-js";

/**
 * Single sign-on per team (spec 011): the team's own OIDC identity provider, the email domains it
 * proves by DNS, just-in-time members, and the requirement that members sign in through it. The
 * shell's gate (not this plugin) answers a team's `sso-required` refusals.
 */
export default definePlugin({
  id: "sso-oidc",
  name: "Single sign-on",
  routes: [
    { path: "/settings/sso", component: lazy(() => import("./pages/team-sso")) },
    // Signed out, or signed in (to start a session for one team): an email or a team's slug.
    { path: "/sign-in/sso", component: lazy(() => import("./pages/sign-in-sso")), public: true },
    // Where an existing account finishes connecting (R4); it handles both sessions itself.
    { path: "/sso/connect", component: lazy(() => import("./pages/connect")), public: true },
  ],
  nav: [
    {
      label: "Single sign-on",
      href: "/settings/sso",
      icon: KeyRound,
      group: "team",
      order: 890,
      permission: "sso-oidc:manage",
    },
  ],
  commands: () => [{ label: "Single sign-on", hint: "Team", href: "/settings/sso" }],
});
