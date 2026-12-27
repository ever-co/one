// @vitest-environment jsdom
// `/projects/new` with the plugins that offer other ways to start a project (spec 083): the
// projects plugin draws what they register (`projectCreateOptions`) and imports none of them. The
// deploy-flow plugin's "From a Git repository" is offered to those who may create a flow, and opens
// its deploy screens.
import "./test/api-stub";

import deployFlow from "@ever-one/plugin-deploy-flow";
import projects from "@ever-one/plugin-projects";
import { installPlugins, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, render, screen } from "@solidjs/testing-library";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });

const PATH = "/projects/new";
const page = projects.routes?.find((r) => r.path === PATH);
const ME = "/v1/auth/me";
/** The most the page's module may take to load under a loaded machine: a bound, never a wait. */
const LOAD_BOUND = 180_000;

function show() {
  if (!page) throw new Error("the new project page is not routed");
  installPlugins([projects, deployFlow]);
  const history = createMemoryHistory();
  history.set({ value: PATH });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={PATH} component={page.component} />
    </MemoryRouter>
  ));
}

describe("the new project page's other ways to start", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
    // The page is lazy: its module is loaded here, and the tests start once it is (the load is
    // waited on, not a longer timer in each test).
    await (page?.component as { preload?: () => Promise<unknown> } | undefined)?.preload?.();
  }, LOAD_BOUND);
  afterEach(() => {
    cleanup();
    installPlugins([]);
  });

  it("offers deploying a Git repository, which opens the deploy screens", async () => {
    show();
    const entry = await screen.findByRole("link", { name: /From a Git repository/ });
    expect(entry.getAttribute("href")).toBe("/deploy/git");
    expect(screen.getByRole("navigation", { name: "Or start from" })).toBeTruthy();
  });

  it("offers it only with deploy-flow:create", async () => {
    const saved = stub.fixtures[ME];
    const me = saved as { workspace: { permissions: string[] } };
    stub.fixtures[ME] = {
      ...me,
      workspace: {
        ...me.workspace,
        permissions: me.workspace.permissions.filter((p) => p !== "deploy-flow:create"),
      },
    };
    try {
      await refreshSession();
      show();
      // The page's own forms are there; the entry is not.
      await screen.findByText(/No repository is needed/);
      expect(screen.queryByRole("link", { name: /From a Git repository/ })).toBeNull();
      expect(screen.queryByRole("navigation", { name: "Or start from" })).toBeNull();
    } finally {
      stub.fixtures[ME] = saved;
      await refreshSession();
    }
  });
});
