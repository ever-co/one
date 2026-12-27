// @vitest-environment jsdom
// The Settings tab of a resource when the list of resource kinds cannot be read. Without the kinds
// the page cannot tell that a resource is managed elsewhere (an adopted thing), so it offers its
// labels only, and says why. Its own file: the kinds are read once per page load, and here the
// first read fails.
import "./test/api-stub";

import resources from "@ever-one/plugin-resources";
import { installPlugins, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, render, screen } from "@solidjs/testing-library";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { adoptedShopResource, stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });

const PATH = "/projects/:projectId/env/:env/r/:name/:tab?";
const page = resources.routes?.find((r) => r.path === PATH);
const SLOW = { timeout: 15_000 };
const KINDS = "/v1/resources/kinds";
const LIST = "/v1/resources?project=acme-site&environment=production";

function show(url: string) {
  if (!page) throw new Error("the resource page is not routed");
  installPlugins([resources]);
  const history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={PATH} component={page.component} />
    </MemoryRouter>
  ));
}

describe("the Settings tab without the kinds", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
  });
  afterEach(() => cleanup());

  it("offers only labels for a resource when the kinds cannot be read, and the rest once they can", async () => {
    const kinds = stub.fixtures[KINDS];
    const list = stub.fixtures[LIST] as unknown[];
    stub.fixtures[LIST] = [...list, adoptedShopResource];
    stub.fixtures[KINDS] = new stub.Answer(500, {
      type: "urn:ever-one:internal",
      title: "Internal error",
      status: 500,
      detail: "",
    });
    try {
      show("/projects/acme-site/env/production/r/shop/settings");
      await screen.findByRole("heading", { level: 1, name: "shop" }, SLOW);
      await screen.findByText(/could not be read/, {}, SLOW);
      expect(screen.getByRole("button", { name: "Save labels" })).toBeTruthy();
      expect(screen.queryByRole("button", { name: /^(Place|Move)$/ })).toBeNull();
      expect(screen.queryByRole("button", { name: "Clone" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Delete this resource" })).toBeNull();
      expect(screen.queryByText("Protect from deletion")).toBeNull();

      // Control: once the kinds can be read, an app's Settings offer all of them again, and the
      // adopted resource's say it is managed in place.
      stub.fixtures[KINDS] = kinds;
      cleanup();
      show("/projects/acme-site/env/production/r/web/settings");
      await screen.findByRole("heading", { level: 1, name: "web" }, SLOW);
      await screen.findByRole("button", { name: "Delete this resource" }, SLOW);
      expect(screen.getByRole("button", { name: "Clone" })).toBeTruthy();
      expect(screen.queryByText(/could not be read/)).toBeNull();
      cleanup();
      show("/projects/acme-site/env/production/r/shop/settings");
      await screen.findByText("Managed in place", {}, SLOW);
      expect(screen.queryByRole("button", { name: "Delete this resource" })).toBeNull();
    } finally {
      stub.fixtures[KINDS] = kinds;
      stub.fixtures[LIST] = list;
    }
  });
});
