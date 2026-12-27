import { definePlugin } from "@ever-one/plugin-sdk";
import Boxes from "lucide-solid/icons/boxes";
import Hammer from "lucide-solid/icons/hammer";
import { lazy } from "solid-js";

/** The kinds that build an image from a Git source (spec 032: an `app` or a `stack`). */
const KINDS_THAT_BUILD = ["app", "stack"];

/**
 * Builds: the tasks that ran on a runner (renders, framework plugin changes), the image builds of
 * spec 032 (each with its own page, and a Build tab on the resource), and the image registries
 * builds push to.
 */
export default definePlugin({
  id: "builds",
  name: "Builds",
  routes: [
    { path: "/builds", component: lazy(() => import("./pages/team-builds")) },
    { path: "/builds/:buildId", component: lazy(() => import("./pages/build")) },
    {
      path: "/projects/:projectId/builds",
      component: lazy(() => import("./pages/project-builds")),
    },
    {
      path: "/settings/image-registries",
      component: lazy(() => import("./pages/image-registries")),
    },
  ],
  nav: [
    {
      label: "Builds",
      href: "/builds",
      icon: Hammer,
      group: "workspace",
      section: "activity",
      order: 35,
      permission: "tasks:read",
    },
    {
      label: "Builds",
      href: "/projects/:projectId/builds",
      icon: Hammer,
      group: "project",
      section: "deliver",
      order: 35,
      permission: "tasks:read",
    },
    {
      label: "Image registries",
      href: "/settings/image-registries",
      icon: Boxes,
      group: "team",
      order: 292,
      permission: "registry:read",
    },
  ],
  resourceTabs: [
    {
      id: "build",
      label: "Build",
      kinds: KINDS_THAT_BUILD,
      order: 19,
      permission: "builds:read",
      component: lazy(() => import("./build-tab")),
    },
  ],
  commands: () => [
    { label: "All builds", href: "/builds" },
    { label: "Image registries", hint: "Team", href: "/settings/image-registries" },
  ],
});
