import { definePlugin } from "@ever-one/plugin-sdk";
import GitPullRequest from "lucide-solid/icons/git-pull-request";
import { lazy } from "solid-js";

/**
 * Preview environments (spec 033 / H12): a project's previews, one preview's page with its
 * approval, wake, extend and removal, and the project's preview settings. Live on
 * `previews:<workspace>`.
 */
export default definePlugin({
  id: "previews",
  name: "Previews",
  routes: [
    {
      path: "/projects/:projectId/previews",
      component: lazy(() => import("./pages/project-previews")),
    },
    {
      path: "/projects/:projectId/previews/settings",
      component: lazy(() => import("./pages/preview-settings")),
    },
    {
      path: "/projects/:projectId/previews/:previewId",
      component: lazy(() => import("./pages/preview-detail")),
    },
  ],
  nav: [
    {
      label: "Previews",
      href: "/projects/:projectId/previews",
      icon: GitPullRequest,
      group: "project",
      section: "deliver",
      order: 34,
      permission: "previews:read",
    },
  ],
});
