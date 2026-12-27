// Runs with `node --test` (no test framework): Node strips the types of `index.ts` on import.
// The resource page's regions (spec 046 A-H25-3): tabs and actions follow the registry.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  actionsFor,
  definePlugin,
  foundHeadersFor,
  foundItemActionsFor,
  installedPlugins,
  installPlugins,
  projectCreateOptionsFor,
  serverSectionsFor,
  tabsFor,
} from "./index.ts";

const component = () => null;
const resource = (kind) => ({
  id: "res_1",
  project_id: "prj_1",
  environment_id: "env_1",
  environment: "production",
  kind,
  name: "web",
  spec: {},
  labels: {},
  status: { phase: "running" },
});

const core = definePlugin({
  id: "resources",
  name: "Resources",
  resourceTabs: [
    { id: "settings", label: "Settings", kinds: "*", order: 100, component },
    { id: "overview", label: "Overview", kinds: "*", order: 10, component },
  ],
});
const volumes = definePlugin({
  id: "volumes",
  name: "Volumes",
  resourceTabs: [{ id: "volumes", label: "Volumes", kinds: ["app", "job"], order: 70, component }],
  resourceActions: [
    { id: "snapshot", label: "Snapshot", kinds: ["volume"], run: () => {} },
    { id: "restart", label: "Restart", kinds: ["app"], order: 20, permission: "deploy:write" },
  ],
});
const terminal = definePlugin({
  id: "console",
  name: "Console",
  resourceTabs: [
    {
      id: "terminal",
      label: "Terminal",
      kinds: "*",
      order: 90,
      permission: "console:exec",
      component,
    },
    {
      id: "source",
      label: "Source",
      kinds: ["app"],
      order: 55,
      component,
      when: (r) => Boolean(r.spec.source),
    },
  ],
});
const all = [terminal, volumes, core];
const ids = (list) => list.map((item) => item.id);

test("tabs are those of the resource's kind, in order", () => {
  assert.deepEqual(ids(tabsFor(all, resource("app"))), [
    "overview",
    "volumes",
    "terminal",
    "settings",
  ]);
  // A kind without volumes shows no Volumes tab; known-good control: an app does (above).
  assert.deepEqual(ids(tabsFor(all, resource("database"))), ["overview", "terminal", "settings"]);
});

test("a tab behind a permission shows only to those who hold it", () => {
  const member = (permission) => permission !== "console:exec";
  assert.deepEqual(ids(tabsFor(all, resource("app"), member)), ["overview", "volumes", "settings"]);
  // Control: the same call with the permission shows it.
  assert.ok(ids(tabsFor(all, resource("app"), () => true)).includes("terminal"));
});

test("a tab's own condition decides per resource", () => {
  const bound = { ...resource("app"), spec: { source: { repository: "acme/web" } } };
  assert.ok(ids(tabsFor(all, bound)).includes("source"));
  assert.ok(!ids(tabsFor(all, resource("app"))).includes("source"));
});

test("two plugins claiming one tab id: the first in order keeps it", () => {
  const rival = definePlugin({
    id: "rival",
    name: "Rival",
    resourceTabs: [{ id: "overview", label: "Summary", kinds: "*", order: 50, component }],
  });
  const tabs = tabsFor([rival, ...all], resource("app"));
  assert.equal(tabs.filter((t) => t.id === "overview").length, 1);
  assert.equal(tabs.find((t) => t.id === "overview").label, "Overview");
});

test("actions follow the same rules", () => {
  assert.deepEqual(ids(actionsFor(all, resource("app"))), ["restart"]);
  assert.deepEqual(ids(actionsFor(all, resource("volume"))), ["snapshot"]);
  assert.deepEqual(ids(actionsFor(all, resource("app"), () => false)), []);
  assert.deepEqual(ids(actionsFor(all, resource("database"))), []);
});

test("a tab id is a URL segment", () => {
  assert.throws(
    () =>
      definePlugin({
        id: "bad",
        name: "Bad",
        resourceTabs: [{ id: "My Tab", label: "x", kinds: "*", component }],
      }),
    /invalid resource tab id/,
  );
});

test("the shell's plugin list is what pages read back", () => {
  assert.deepEqual(installedPlugins(), []);
  installPlugins(all);
  assert.equal(installedPlugins(), all);
  installPlugins([]);
});

test("a server's page gets other plugins' sections in order, for those who may see them", () => {
  const component = () => null;
  const plugins = [
    definePlugin({
      id: "discovery",
      name: "Discovery",
      serverSections: [
        { id: "found", order: 120, permission: "discovery:read", component },
        { id: "plan", order: 110, component },
      ],
    }),
    definePlugin({ id: "other", name: "Other", serverSections: [{ id: "notes", component }] }),
  ];
  assert.deepEqual(
    serverSectionsFor(plugins).map((s) => s.id),
    ["notes", "plan", "found"],
  );
  assert.deepEqual(
    serverSectionsFor(plugins, (p) => p !== "discovery:read").map((s) => s.id),
    ["notes", "plan"],
  );
  assert.deepEqual(serverSectionsFor([]), []);
});

// Spec 083: `/projects/new` offers the ways to start a project that other plugins register.
test("the ways to start a project: in order, for those who may, one per id", () => {
  const plugins = [
    definePlugin({
      id: "deploy-flow",
      name: "Deploy from Git",
      projectCreateOptions: [
        {
          id: "from-git",
          label: "From a Git repository",
          href: "/deploy/git",
          order: 10,
          permission: "deploy-flow:create",
        },
      ],
    }),
    definePlugin({
      id: "imports",
      name: "Imports",
      projectCreateOptions: [
        { id: "from-archive", label: "From an archive", href: "/imports/new" },
        // A second claim on an id that sorts after the first is dropped.
        { id: "from-git", label: "Rival", href: "/rival", order: 50 },
      ],
    }),
  ];
  const hrefs = (list) => list.map((o) => o.href);
  assert.deepEqual(hrefs(projectCreateOptionsFor(plugins)), ["/deploy/git", "/imports/new"]);
  assert.deepEqual(hrefs(projectCreateOptionsFor([plugins[0]])), ["/deploy/git"]);
  // Without the permission the entry is not offered; the control above holds it.
  assert.deepEqual(
    hrefs(projectCreateOptionsFor([plugins[0]], (p) => p !== "deploy-flow:create")),
    [],
  );
  assert.deepEqual(projectCreateOptionsFor([]), []);
});

test("a Found page's head gets the cards of its place's source kind, a prefix matching", () => {
  const plugins = [
    definePlugin({
      id: "accounts",
      name: "Accounts",
      foundHeaders: [
        { id: "account", sourceKinds: ["account.*"], permission: "accounts:read", component },
      ],
      foundItemActions: [
        { id: "adopt", kinds: ["cloud.server"], order: 10, permission: "accounts:read", component },
        { id: "import", kinds: ["app.project"], order: 20, component },
        { id: "chip", kinds: ["cloud.*"], order: 5, component },
      ],
    }),
    definePlugin({
      id: "notes",
      name: "Notes",
      foundHeaders: [{ id: "note", sourceKinds: "*", order: 200, component }],
      foundItemActions: [{ id: "adopt", kinds: "*", order: 1, component }],
    }),
  ];
  assert.deepEqual(ids(foundHeadersFor(plugins, "account.fake")), ["account", "note"]);
  // Control: a server's place gets no account card, and `account.` alone is no account kind.
  assert.deepEqual(ids(foundHeadersFor(plugins, "node")), ["note"]);
  assert.deepEqual(ids(foundHeadersFor(plugins, "accountant")), ["note"]);
  assert.deepEqual(ids(foundHeadersFor(plugins, "account.fake", (p) => p !== "accounts:read")), [
    "note",
  ]);
  // Item actions: by kind and prefix, in order; one id claimed twice keeps the first in order.
  const server = foundItemActionsFor(plugins, "cloud.server");
  assert.deepEqual(ids(server), ["adopt", "chip"]);
  assert.equal(server[0].kinds, "*");
  assert.deepEqual(ids(foundItemActionsFor(plugins, "app.project")), ["adopt", "import"]);
  assert.deepEqual(ids(foundItemActionsFor(plugins, "container")), ["adopt"]);
  assert.deepEqual(ids(foundItemActionsFor([], "cloud.server")), []);
});
