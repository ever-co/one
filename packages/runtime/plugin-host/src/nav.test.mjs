// Runs with `node --test` (no test framework): Node strips the types of `index.ts` on import. The
// navigation as data: sections, the current item, scope-aware items.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  activeNavItem,
  checklistFor,
  definePlugin,
  fillHref,
  NAV_SECTIONS,
  navFor,
  navTree,
  overviewCardsFor,
  PINNED_MAX,
  pageCrumbs,
  pinnedFor,
  projectCardsFor,
  projectKindOf,
  scopeSwitchersFor,
  setPageCrumbs,
  setProjectKind,
} from "./index.ts";

const item = (label, href, extra = {}) => ({ label, href, group: "project", ...extra });
const core = definePlugin({
  id: "projects",
  name: "Projects",
  nav: [
    { label: "Projects", href: "/", group: "workspace", order: 10 },
    item("Overview", "/projects/:projectId", { order: 10 }),
  ],
});
const resources = definePlugin({
  id: "resources",
  name: "Resources",
  nav: [
    item("Resources", "/projects/:projectId/resources", {
      order: 25,
      match: ["/projects/:projectId/env/"],
      environments: true,
    }),
    item("Environments", "/projects/:projectId/environments", { order: 26 }),
  ],
});
const deployments = definePlugin({
  id: "deployments",
  name: "Deployments",
  nav: [
    { label: "Deployments", href: "/deployments", group: "workspace", section: "activity" },
    item("Deployments", "/projects/:projectId/deployments", { section: "deliver", order: 30 }),
  ],
});
const zero = definePlugin({
  id: "surfaces",
  name: "Surfaces",
  nav: [
    item("Dashboard", "/projects/:projectId/surfaces", {
      section: "zero",
      when: (scope) => scope.projectKind !== "app",
    }),
  ],
});
// A later area brings its own section; nothing in the shell changes for it.
const functions = definePlugin({
  id: "functions",
  name: "Functions",
  navSections: [{ id: "functions", label: "Functions", group: "workspace", order: 450 }],
  nav: [
    { label: "Functions", href: "/functions", group: "workspace", section: "functions" },
    { label: "Sandboxes", href: "/sandboxes", group: "workspace", section: "no-such-section" },
  ],
});
const all = [zero, deployments, resources, core, functions];
const shape = (parts) =>
  parts.map((p) => [p.section?.label ?? null, p.items.map((i) => i.label).join(", ")]);

test("a group is its top items, then its sections in order, without empty ones", () => {
  assert.deepEqual(shape(navTree(all, "project", { projectId: "shop", projectKind: "zero" })), [
    [null, "Overview, Resources, Environments"],
    ["Deliver", "Deployments"],
    ["Ever Zero", "Dashboard"],
  ]);
  // No "Observe" or "Configure" heading: nothing is in them here.
});

test("a plugin adds a section of its own; an item in a section nobody declared sits at the top", () => {
  assert.deepEqual(shape(navTree(all, "workspace")), [
    [null, "Projects, Sandboxes"],
    ["Functions", "Functions"],
    ["Activity", "Deployments"],
  ]);
});

test("a plugin's definition of a section wins over the host's", () => {
  const renamed = definePlugin({
    id: "renamer",
    name: "Renamer",
    navSections: [{ id: "activity", label: "Work", group: "workspace", order: 1 }],
  });
  assert.deepEqual(shape(navTree([renamed, ...all], "workspace"))[1], ["Work", "Deployments"]);
});

test("an item can show only where it applies", () => {
  const app = { projectId: "shop", projectKind: "app" };
  const labels = (scope) => navFor(all, "project", scope).map((i) => i.label);
  assert.ok(!labels(app).includes("Dashboard"));
  // Control: the same item on a Zero project, and before the kind is known.
  assert.ok(labels({ projectId: "site", projectKind: "zero" }).includes("Dashboard"));
  assert.ok(labels({ projectId: "site" }).includes("Dashboard"));
});

test("the current item is the longest match, on a segment boundary", () => {
  const items = navFor(all, "project", { projectId: "shop" });
  const at = (path) => activeNavItem(items, path, "shop")?.label ?? null;
  assert.equal(at("/projects/shop"), "Overview");
  // Overview is a prefix of every project page; it is not the current item there.
  assert.equal(at("/projects/shop/resources"), "Resources");
  assert.equal(at("/projects/shop/deployments/dpl_1"), "Deployments");
  // A resource's page lives under /env/: the Resources item claims it with `match`.
  assert.equal(at("/projects/shop/env/production/r/web/settings"), "Resources");
  // A longer name is another page, not a page under this one.
  assert.equal(at("/projects/shop/resources-old"), "Overview");
  assert.equal(at("/projects/other/resources"), null);
  const workspace = navFor(all, "workspace");
  assert.equal(activeNavItem(workspace, "/", null)?.label, "Projects");
  assert.equal(activeNavItem(workspace, "/deployments", null)?.label, "Deployments");
  // "/" matches only itself.
  assert.equal(activeNavItem(workspace, "/settings/team", null), null);
});

test("hrefs fill the project in, encoded", () => {
  assert.equal(fillHref("/projects/:projectId/logs", "my shop"), "/projects/my%20shop/logs");
  assert.equal(fillHref("/logs", null), "/logs");
});

test("every host section belongs to a group and has a unique id in it", () => {
  const seen = new Set();
  for (const s of NAV_SECTIONS) {
    assert.match(s.id, /^[a-z][a-z0-9-]*$/);
    assert.ok(!seen.has(`${s.group}/${s.id}`), `${s.group}/${s.id}`);
    seen.add(`${s.group}/${s.id}`);
  }
});

test("scope switchers come in order", () => {
  const component = () => null;
  const a = definePlugin({
    id: "a",
    name: "A",
    scopeSwitchers: [{ id: "environment", order: 20, needsProject: true, component }],
  });
  const b = definePlugin({
    id: "b",
    name: "B",
    scopeSwitchers: [{ id: "project", order: 10, component }],
  });
  assert.deepEqual(
    scopeSwitchersFor([a, b]).map((s) => s.id),
    ["project", "environment"],
  );
});

test("the Overview's cards and checklist come from the plugins, in order, by permission", () => {
  const card = () => null;
  const done = async () => true;
  const a = definePlugin({
    id: "a",
    name: "A",
    overviewCards: [{ id: "servers", order: 40, component: card, permission: "compute:read" }],
    checklist: [{ id: "attach", label: "Attach a server", href: "/x", order: 30, done }],
    projectCards: [card],
  });
  const b = definePlugin({
    id: "b",
    name: "B",
    overviewCards: [{ id: "projects", order: 10, component: card }],
    checklist: [
      { id: "project", label: "Create a project", href: "/y", order: 10, done },
      { id: "invite", label: "Invite", href: "/z", permission: "teams:invite", done },
    ],
  });
  assert.deepEqual(
    overviewCardsFor([a, b]).map((c) => c.id),
    ["projects", "servers"],
  );
  // Without the permission the card is not offered (the API would refuse its reads anyway).
  assert.deepEqual(
    overviewCardsFor([a, b], () => false).map((c) => c.id),
    ["projects"],
  );
  assert.deepEqual(
    checklistFor([a, b]).map((s) => s.id),
    ["project", "attach", "invite"],
  );
  assert.deepEqual(
    checklistFor([a, b], (p) => p !== "teams:invite").map((s) => s.id),
    ["project", "attach"],
  );
  assert.equal(projectCardsFor([a, b]).length, 1);
  // An ordered card goes before a bare one of an earlier plugin.
  const first = () => null;
  const c = definePlugin({
    id: "c",
    name: "C",
    projectCards: [{ id: "resources", order: 10, component: first }],
  });
  assert.equal(projectCardsFor([a, c])[0], first);
});

test("a page's crumbs and a project's kind are what was last said", () => {
  assert.deepEqual(pageCrumbs(), []);
  setPageCrumbs([{ label: "web" }]);
  assert.deepEqual(pageCrumbs(), [{ label: "web" }]);
  setPageCrumbs([]);
  assert.equal(projectKindOf("shop"), undefined);
  setProjectKind("shop", "app");
  assert.equal(projectKindOf("shop"), "app");
  // What is known of one project says nothing of another.
  assert.equal(projectKindOf("site"), undefined);
  assert.equal(projectKindOf(null), undefined);
});

test("a phone's bottom bar holds the pinned items of the scope, in pin order, at most three", () => {
  const icon = undefined;
  const plugins = [
    definePlugin({
      id: "a",
      name: "A",
      nav: [
        { label: "Overview", href: "/overview", group: "workspace", pin: 10, icon },
        { label: "Projects", href: "/", group: "workspace", pin: 20, icon },
        { label: "Domains", href: "/domains", group: "workspace", icon },
        { label: "Resources", href: "/projects/:projectId/resources", group: "project", pin: 20 },
        { label: "Home", href: "/projects/:projectId", group: "project", pin: 10 },
      ],
    }),
    definePlugin({
      id: "b",
      name: "B",
      nav: [
        { label: "Operations", href: "/operations", group: "workspace", pin: 30 },
        { label: "Builds", href: "/builds", group: "workspace", pin: 40 },
        {
          label: "Zero only",
          href: "/projects/:projectId/zero",
          group: "project",
          pin: 5,
          when: (scope) => scope.projectKind === "zero",
        },
      ],
    }),
  ];
  assert.equal(PINNED_MAX, 3);
  assert.deepEqual(
    pinnedFor(plugins, "workspace").map((n) => n.label),
    ["Overview", "Projects", "Operations"],
  );
  assert.deepEqual(
    pinnedFor(plugins, "project", { projectId: "shop", projectKind: "app" }).map((n) => n.label),
    ["Home", "Resources"],
  );
});
