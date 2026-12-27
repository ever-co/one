// @vitest-environment jsdom
// The resource page's regions (spec 046 A-H25-3): its tabs and actions come from the plugins the
// app runs with, for the resource's kind and the person's permissions. The page is rendered on the
// stubbed API with the real resources plugin and a stand-in feature plugin beside it.
import "./test/api-stub";

import resources from "@ever-one/plugin-resources";
import { definePlugin, installPlugins, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { adoptedShopResource, stub } from "./test/api-stub";

// Each test waits for lazy chunks; on a busy shared runner that takes more than the default 5 s.
vi.setConfig({ testTimeout: 30_000 });

const PATH = "/projects/:projectId/env/:env/r/:name/:tab?";
const page = resources.routes?.find((r) => r.path === PATH);

// The page and each tab are lazy chunks; on a busy runner one takes more than the default second.
const SLOW = { timeout: 15_000 };

const ran = vi.fn();
const feature = definePlugin({
  id: "feature",
  name: "Feature",
  resourceTabs: [
    {
      id: "logs",
      label: "Logs",
      kinds: ["app", "job"],
      order: 30,
      component: () => <p>log lines</p>,
    },
    {
      id: "backups",
      label: "Backups",
      kinds: ["database"],
      order: 75,
      component: () => <p>none</p>,
    },
    {
      id: "terminal",
      label: "Terminal",
      kinds: "*",
      order: 90,
      permission: "console:exec-nobody-holds",
      component: () => <p>shell</p>,
    },
  ],
  resourceActions: [
    { id: "restart", label: "Restart", kinds: ["app"], run: ran },
    {
      id: "logs",
      label: "Open logs",
      kinds: ["app"],
      order: 20,
      href: (r) => `/logs?resource=${r.id}`,
    },
    { id: "snapshot", label: "Snapshot", kinds: ["volume"], run: () => {} },
  ],
});

function show(url: string) {
  if (!page) throw new Error("the resource page is not routed");
  installPlugins([resources, feature]);
  const history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={PATH} component={page.component} />
    </MemoryRouter>
  ));
}

describe("the resource page", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
  });
  afterEach(() => {
    cleanup();
    installPlugins([]);
    stub.unmatched.splice(0);
  });

  it("shows the tabs of the resource's kind, in order, and only those the person may use", async () => {
    show("/projects/acme-site/env/production/r/web");
    const tabs = await waitFor(() => {
      const found = screen.getAllByRole("tab").map((t) => t.textContent);
      expect(found.length).toBeGreaterThan(3);
      return found;
    }, SLOW);
    // An app: the core tabs (Processes, what its target runs now: spec 026 / H05), the feature
    // plugin's Logs in its place; no Backups (a database's tab) and no Terminal (a permission
    // nobody in this session holds).
    expect(tabs).toEqual([
      "Overview",
      "Processes",
      "Spec",
      "Releases",
      "Logs",
      "Operations",
      "Settings",
    ]);
    expect(screen.getByRole("heading", { level: 1, name: "web" })).toBeTruthy();
  });

  it("opens the tab the address names, and falls back to Overview for one it does not have", async () => {
    show("/projects/acme-site/env/production/r/web/logs");
    await waitFor(() => expect(screen.getByText("log lines")).toBeTruthy(), SLOW);
    expect(screen.getByRole("tab", { name: "Logs" }).getAttribute("aria-selected")).toBe("true");
    cleanup();
    show("/projects/acme-site/env/production/r/web/backups");
    await waitFor(
      () =>
        expect(screen.getByRole("tab", { name: "Overview" }).getAttribute("aria-selected")).toBe(
          "true",
        ),
      SLOW,
    );
    expect(screen.queryByText("none")).toBeNull();
  });

  it("puts a tab in the address when it is chosen", async () => {
    show("/projects/acme-site/env/production/r/web");
    const spec = await screen.findByRole("tab", { name: "Spec" }, SLOW);
    fireEvent.click(spec);
    await waitFor(() => expect(spec.getAttribute("aria-selected")).toBe("true"), SLOW);
    await waitFor(() => expect(screen.getByRole("region", { name: "Spec" })).toBeTruthy(), SLOW);
  });

  it("says where a resource managed elsewhere runs, not a target it never waits for", async () => {
    const list = "/v1/resources?project=acme-site&environment=production";
    const saved = stub.fixtures[list];
    stub.fixtures[list] = [...(saved as unknown[]), adoptedShopResource];
    try {
      show("/projects/acme-site/env/production/r/shop");
      await screen.findByRole("heading", { level: 1, name: "shop" }, SLOW);
      // The kind says it is managed elsewhere; its label says where (header and Overview).
      await waitFor(
        () =>
          expect(
            screen.getAllByText("Runs on Demo server, managed in place").length,
          ).toBeGreaterThan(0),
        SLOW,
      );
      expect(screen.queryByText("Waiting for a target")).toBeNull();
      expect(screen.queryByText("Nothing is wrong with it")).toBeNull();
      // Control: an app of the same phase still waits for its target.
      cleanup();
      show("/projects/acme-site/env/production/r/web");
      await screen.findByRole("heading", { level: 1, name: "web" }, SLOW);
      await waitFor(
        () => expect(screen.getAllByText("Waiting for a target").length).toBeGreaterThan(0),
        SLOW,
      );
      expect(screen.queryByText(/managed in place/)).toBeNull();
    } finally {
      stub.fixtures[list] = saved;
    }
  });

  // The server refuses placing, cloning, protecting and deleting a resource managed elsewhere (409
  // `managed-elsewhere`), so its Settings tab never offers them.
  it("offers only labels in the Settings of a resource managed elsewhere, and says where it is released", async () => {
    const list = "/v1/resources?project=acme-site&environment=production";
    const saved = stub.fixtures[list];
    stub.fixtures[list] = [...(saved as unknown[]), adoptedShopResource];
    try {
      show("/projects/acme-site/env/production/r/shop/settings");
      await screen.findByRole("heading", { level: 1, name: "shop" }, SLOW);
      await waitFor(() => expect(screen.getByText("Managed in place")).toBeTruthy(), SLOW);
      expect(screen.getByText(/Discovered → Adopted/)).toBeTruthy();
      expect(screen.getByRole("button", { name: "Save labels" })).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Place" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Move" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Clone" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Delete this resource" })).toBeNull();
      expect(screen.queryByText("Protect from deletion")).toBeNull();
      // Control: an app's Settings offer all of them.
      cleanup();
      show("/projects/acme-site/env/production/r/web/settings");
      await screen.findByRole("heading", { level: 1, name: "web" }, SLOW);
      await screen.findByRole("button", { name: "Delete this resource" }, SLOW);
      expect(screen.getByRole("button", { name: "Clone" })).toBeTruthy();
      expect(screen.getByRole("button", { name: /^(Place|Move)$/ })).toBeTruthy();
      expect(screen.queryByText("Managed in place")).toBeNull();
    } finally {
      stub.fixtures[list] = saved;
    }
  });

  it("offers the actions of the resource's kind: a button that runs, a link that opens", async () => {
    show("/projects/acme-site/env/production/r/web");
    const restart = await screen.findByRole("button", { name: "Restart" }, SLOW);
    fireEvent.click(restart);
    expect(ran).toHaveBeenCalledTimes(1);
    expect(ran.mock.calls[0]?.[0]).toMatchObject({ name: "web", kind: "app" });
    expect(screen.getByRole("link", { name: "Open logs" }).getAttribute("href")).toBe(
      "/logs?resource=res_01JC0000000000000000000001",
    );
    // A volume's action is not an app's.
    expect(screen.queryByRole("button", { name: "Snapshot" })).toBeNull();
  });
});
