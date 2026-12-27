import { api, definePlugin } from "@ever-one/plugin-sdk";
import { lazy } from "solid-js";

const DeployPage = lazy(() => import("./pages/deploy"));

/**
 * Deploy from a Git repository in one flow (spec 083 / H62): the deploy screens (`/deploy/git`, and
 * `/projects/:p/deploy/git` with the project fixed) and the follow page of a flow
 * (`/deploy/flows/:id`), where a flow started here, from the command line, the API or MCP is
 * followed to its address. The plugin calls REST only and imports no other plugin: it is entered
 * from the Overview's getting-started list, `/projects/new` ("From a Git repository"), a card on an
 * app project's page and the command palette.
 */
export default definePlugin({
  id: "deploy-flow",
  name: "Deploy from Git",
  routes: [
    { path: "/deploy/git", component: DeployPage },
    { path: "/projects/:p/deploy/git", component: DeployPage },
    { path: "/deploy/flows/:id", component: lazy(() => import("./pages/follow")) },
  ],
  checklist: [
    {
      id: "deploy-from-git",
      label: "Deploy something from a Git repository",
      description: "Paste its address: it is read, planned, and deployed once you confirm.",
      href: "/deploy/git",
      // After "Create a project" (10): the other way to the first running app.
      order: 15,
      permission: "deploy-flow:create",
      // Done once a flow has succeeded: one only detected or planned made nothing.
      done: async () =>
        (
          (await api.get<{ flows?: unknown[] }>("/v1/deploy-flow/flows?status=succeeded&limit=1"))
            .flows ?? []
        ).length > 0,
    },
  ],
  projectCards: [
    { id: "deploy-from-git", order: 90, component: lazy(() => import("./project-card")) },
  ],
  // Plan §8's entries: a deploy of a repository makes its project, so `/projects/new` offers it
  // beside the page's own forms, to those who may create a flow.
  projectCreateOptions: [
    {
      id: "deploy-from-git",
      label: "From a Git repository",
      description:
        "Paste its address: the project, its app and what it needs are made in one flow.",
      href: "/deploy/git",
      order: 10,
      permission: "deploy-flow:create",
    },
  ],
  commands: () => [{ label: "Deploy from a Git repository", hint: "Deploy", href: "/deploy/git" }],
});
