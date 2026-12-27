import { api, definePlugin, scopedWorkspace } from "@ever-one/plugin-sdk";
import Users from "lucide-solid/icons/users";
import { lazy } from "solid-js";

export default definePlugin({
  id: "teams",
  name: "Teams",
  checklist: [
    {
      id: "teammate",
      label: "Invite a teammate",
      description: "Work on the same projects with the roles you choose.",
      href: "/settings/team",
      order: 50,
      permission: "teams:read",
      done: async () => (await api.get<unknown[]>("/v1/teams/current/members")).length > 1,
    },
  ],
  routes: [
    { path: "/teams/new", component: lazy(() => import("./pages/new-team")) },
    { path: "/settings/team", component: lazy(() => import("./pages/team-settings")) },
    {
      path: "/invite/:token",
      component: lazy(() => import("./pages/accept-invitation")),
      public: true,
    },
  ],
  nav: [
    {
      label: "Team settings",
      href: "/settings/team",
      icon: Users,
      group: "team",
      order: 900,
      permission: "teams:read",
    },
  ],
  // The palette reads this reactively. A session from a team's identity provider reaches that
  // team only and cannot create another, so "Create a team" is not offered then.
  commands: () => [
    ...(scopedWorkspace() ? [] : [{ label: "Create a team", href: "/teams/new" }]),
    {
      label: "Invite a member",
      hint: "Team",
      href: "/settings/team?tab=invitations",
    },
  ],
});
