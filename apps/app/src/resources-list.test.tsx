// @vitest-environment jsdom
// A project's resource list (spec 022) on the stubbed API with the real resources plugin: what each
// resource's card offers. A resource managed elsewhere (an adopted thing, spec 080) is never
// placed, deleted or restored by hand, so its card offers none of those.
import "./test/api-stub";

import resources from "@ever-one/plugin-resources";
import { installPlugins, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { adoptedShopResource, stub } from "./test/api-stub";

// Each test waits for lazy chunks; on a busy shared runner that takes more than the default 5 s.
vi.setConfig({ testTimeout: 30_000 });

const PATH = "/projects/:projectId/resources";
const page = resources.routes?.find((r) => r.path === PATH);
const SLOW = { timeout: 15_000 };

const ACTIVE = "/v1/resources?project=acme-site";
const DELETED = "/v1/resources?project=acme-site&deleted=true";

function show(url: string) {
  if (!page) throw new Error("the resource list is not routed");
  installPlugins([resources]);
  const history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={PATH} component={page.component} />
    </MemoryRouter>
  ));
}

describe("the resource list", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
  });
  afterEach(() => cleanup());

  it("offers no Place, Move or Delete on a resource managed elsewhere, and names no target for it", async () => {
    const saved = stub.fixtures[ACTIVE] as Record<string, unknown>[];
    stub.fixtures[ACTIVE] = [...saved, adoptedShopResource];
    try {
      show("/projects/acme-site/resources");
      // The app's card offers its actions once the kinds are read; the adopted one's never does.
      await screen.findByRole("button", { name: "Delete" }, SLOW);
      await screen.findByText("Runs on Demo server, managed in place", {}, SLOW);
      expect(screen.getAllByRole("button", { name: "Delete" })).toHaveLength(1);
      expect(screen.getAllByRole("button", { name: /^(Place|Move)$/ })).toHaveLength(1);
      expect(screen.getAllByText("Not placed on a target yet.")).toHaveLength(1);
      // Control: both cards are there, each with its link.
      expect(screen.getAllByRole("link", { name: /^Open/ })).toHaveLength(2);
    } finally {
      stub.fixtures[ACTIVE] = saved;
    }
  });

  it("offers no Restore on a deleted resource managed elsewhere", async () => {
    const gone = { deleted_at: "2026-11-14T09:00:00Z", purge_after: "2026-11-21T09:00:00Z" };
    const web = (stub.fixtures[ACTIVE] as Record<string, unknown>[])[0];
    const saved = stub.fixtures[DELETED];
    stub.fixtures[DELETED] = [
      { ...web, ...gone },
      { ...adoptedShopResource, ...gone },
    ];
    try {
      show("/projects/acme-site/resources?view=deleted");
      await screen.findByRole("button", { name: "Restore" }, SLOW);
      await waitFor(() => expect(screen.getAllByText(/^Deleted /)).toHaveLength(2), SLOW);
      // Control: the deleted app is restored from its card; the adopted one is not.
      expect(screen.getAllByRole("button", { name: "Restore" })).toHaveLength(1);
    } finally {
      stub.fixtures[DELETED] = saved;
    }
  });
});
