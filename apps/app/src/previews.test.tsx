// @vitest-environment jsdom
// Previews in the console (spec 033): the project's previews with what each one allows, the
// approval of an untrusted pull request at the commit shown, and the settings form, which sends the
// whole settings back with what was changed.
import "./test/api-stub";

import previews from "@ever-one/plugin-previews";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };

function show(path: string, url: string) {
  const r = previews.routes?.find((x) => x.path === path);
  if (!r) throw new Error(`no route ${path}`);
  const history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={r.path} component={r.component} />
    </MemoryRouter>
  ));
}

/** Each request the page sends that is not a read, with its body. */
const sent: { method: string; path: string; body: unknown }[] = [];
const fetchFixtures = globalThis.fetch;

describe("previews in the console", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
    await Promise.all(
      (previews.routes ?? []).map((r) =>
        (r.component as { preload?: () => Promise<unknown> }).preload?.(),
      ),
    );
  }, 120_000);
  beforeEach(() => {
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const method = init?.method ?? "GET";
      if (method !== "GET") {
        const url = new URL(String(input), "http://localhost");
        sent.push({
          method,
          path: url.pathname + url.search,
          body: init?.body ? JSON.parse(String(init.body)) : undefined,
        });
        return new Response(JSON.stringify({}), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return fetchFixtures(input, init);
    }) as typeof fetch;
  });
  afterEach(() => {
    cleanup();
    globalThis.fetch = fetchFixtures;
    sent.splice(0);
    stub.unmatched.splice(0);
  });

  it("lists the project's previews and extends one", async () => {
    show("/projects/:projectId/previews", "/projects/acme-site/previews");
    await screen.findByText("PR #42", undefined, SLOW);
    expect(screen.getByText("PR #43")).toBeTruthy();
    expect(screen.getByText("Waiting for approval")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Keep PR #42 30 more days" }));
    await waitFor(() => expect(sent).toHaveLength(1));
    expect(sent[0]).toMatchObject({ method: "POST", path: "/v1/previews/prv_1/extend" });
  });

  it("approves an untrusted pull request at the commit it shows", async () => {
    show("/projects/:projectId/previews/:previewId", "/projects/acme-site/previews/prv_2");
    await screen.findByText("Waiting for a member's approval", undefined, SLOW);
    expect(screen.getAllByText("f0e1d2c3b4a5").length).toBeGreaterThan(0);
    fireEvent.click(screen.getByRole("button", { name: "Approve this commit" }));
    await waitFor(() => expect(sent).toHaveLength(1));
    expect(sent[0]).toEqual({
      method: "POST",
      path: "/v1/previews/prv_2/approve",
      body: { head_sha: "f0e1d2c3b4a5968778695a4b3c2d1e0f98765432" },
    });
  });

  it("saves the settings whole, with what was changed", async () => {
    show("/projects/:projectId/previews/settings", "/projects/acme-site/previews/settings");
    const max = (await screen.findByLabelText(
      "Previews at once",
      undefined,
      SLOW,
    )) as HTMLInputElement;
    expect(max.value).toBe("5");
    fireEvent.input(max, { target: { value: "3" } });
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));
    await waitFor(() => expect(sent).toHaveLength(1));
    const put = sent[0] as { method: string; path: string; body: Record<string, unknown> };
    expect(put.method).toBe("PUT");
    expect(put.path).toBe("/v1/previews/settings?project=acme-site");
    expect(put.body.max_active).toBe(3);
    expect(put.body.untrusted).toBe("approve");
    expect(put.body.copy_max_gib).toBe(50);
    expect(put.body).not.toHaveProperty("sleep_after_hours");
  });
});
