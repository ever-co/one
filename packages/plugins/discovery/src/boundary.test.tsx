import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen } from "@solidjs/testing-library";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import FoundPage from "./pages/found";
import fixture from "./test/small-server.json";
import { routes, signedIn } from "./test/stub";

// The list of what was found throws while `broken` is set: a fault no guard inside it caught.
const fault = vi.hoisted(() => ({ broken: true }));
vi.mock("./found-list", async (importOriginal) => {
  const real = await importOriginal<typeof import("./found-list")>();
  return {
    ...real,
    FoundList: (props: Parameters<typeof real.FoundList>[0]) => {
      if (fault.broken) throw new Error("a fault no guard caught");
      return real.FoundList(props);
    },
  };
});

beforeEach(async () => {
  routes.set("GET /v1/auth/me", signedIn(["discovery:read"]));
  await refreshSession();
  routes.set("GET /v1/discovery/sources", {
    sources: [fixture.place],
    source_kinds: [{ kind: "fixture", title: "Fixtures" }],
    unavailable: [],
    kinds: fixture.kinds,
  });
  routes.set("GET /v1/discovery/items", { items: fixture.items, next: null });
  routes.set("GET /v1/discovery/adoptions", { adoptions: [], next: null });
  routes.set("GET /v1/teams/current/members", []);
});

afterEach(() => cleanup());

// The page is drawn twice, the second time whole. A loaded machine once took 5.9 s for it, past
// vitest's 5 s for a test, so the test waits for each thing it checks, up to WAIT, and its own
// budget is above the three waits: a thing that never shows fails with what was not found.
vi.setConfig({ testTimeout: 30_000 });
const WAIT = { timeout: 8_000 };

describe("the place's last line of defence", () => {
  it("says the place could not be drawn, and draws it again on Try again", async () => {
    const history = createMemoryHistory();
    history.set({ value: "/discovery" });
    render(() => (
      <MemoryRouter history={history}>
        <Route path="/discovery" component={FoundPage} />
      </MemoryRouter>
    ));
    expect(await screen.findByText("Could not draw this place", {}, WAIT)).toBeTruthy();
    fault.broken = false;
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(
      await screen.findByRole("heading", { level: 1, name: "Found on Demo server" }, WAIT),
    ).toBeTruthy();
    expect(await screen.findByRole("button", { name: /^Apps/ }, WAIT)).toBeTruthy();
    expect(screen.queryByText("Could not draw this place")).toBeNull();
  });
});
