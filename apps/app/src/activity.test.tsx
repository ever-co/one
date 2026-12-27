// @vitest-environment jsdom
// The activity centre in the header: the count of what runs or waits, the panel with those and the
// last finished, links to each, and Escape closing it.
import "./test/api-stub";

import programs from "@ever-one/plugin-programs";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

// Each test waits for lazy chunks; on a busy shared runner that takes more than the default 5 s.
vi.setConfig({ testTimeout: 30_000 });

const SLOW = { timeout: 15_000 };
const Activity = programs.headerActions?.[0];

function show() {
  if (!Activity) throw new Error("the programs plugin has no header action");
  const history = createMemoryHistory();
  history.set({ value: "/" });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path="/" component={() => <Activity />} />
      <Route path="/operations/:id" component={() => <p>an operation</p>} />
      <Route path="/r/:id" component={() => <p>a resource</p>} />
    </MemoryRouter>
  ));
}

describe("the activity centre", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
  });
  afterEach(() => {
    cleanup();
    stub.unmatched.splice(0);
  });

  it("counts what runs or waits, and says so to a screen reader", async () => {
    show();
    const button = await screen.findByRole(
      "button",
      { name: "Activity (1 running or waiting)" },
      SLOW,
    );
    expect(button.getAttribute("aria-expanded")).toBe("false");
    expect(button.textContent).toContain("1");
  });

  it("lists what runs and what finished, in words, with links", async () => {
    show();
    fireEvent.click(await screen.findByRole("button", { name: /^Activity/ }, SLOW));
    const panel = await screen.findByRole("region", { name: "Activity" }, SLOW);
    // Running: the waiting wave, with why it waits.
    await waitFor(() => expect(panel.textContent).toContain("Wave"), SLOW);
    expect(panel.textContent).toContain("Waiting for a person");
    // Finished: the rollout, linked to its operation and its resource.
    await waitFor(() => expect(panel.textContent).toContain("Rollout"), SLOW);
    expect(screen.getByRole("link", { name: "Rollout" }).getAttribute("href")).toBe(
      "/operations/prg_02",
    );
    expect(
      screen.getByRole("link", { name: "res_01JC0000000000000000000001" }).getAttribute("href"),
    ).toBe("/r/res_01JC0000000000000000000001");
    expect(screen.getByRole("link", { name: "All operations" }).getAttribute("href")).toBe(
      "/operations",
    );
  });

  it("closes on Escape and gives focus back to its button", async () => {
    show();
    const button = await screen.findByRole("button", { name: /^Activity/ }, SLOW);
    fireEvent.click(button);
    await screen.findByRole("region", { name: "Activity" }, SLOW);
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("region", { name: "Activity" })).toBeNull());
    expect(document.activeElement).toBe(button);
  });

  it("says when nothing runs", async () => {
    const saved = stub.fixtures["/v1/programs?status=active&limit=50"];
    stub.fixtures["/v1/programs?status=active&limit=50"] = [];
    try {
      show();
      // Control: with nothing running the button has no count.
      fireEvent.click(await screen.findByRole("button", { name: "Activity" }, SLOW));
      const panel = await screen.findByRole("region", { name: "Activity" }, SLOW);
      expect(panel.textContent).toContain("Nothing is running.");
    } finally {
      stub.fixtures["/v1/programs?status=active&limit=50"] = saved;
    }
  });
});
