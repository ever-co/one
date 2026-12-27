// @vitest-environment jsdom
// A resource's pipeline in the console (spec 031): a deployment waiting for approval offers approve
// and reject to who may approve, and a new deploy hook shows its token and secret once.
import "./test/api-stub";

import deployments from "@ever-one/plugin-deployments";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };

const route = (path: string) => {
  const r = deployments.routes?.find((x) => x.path === path);
  if (!r) throw new Error(`no route ${path}`);
  return r;
};

function show(path: string, url: string) {
  const r = route(path);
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
const answer = new Map<string, unknown>();
const fetchFixtures = globalThis.fetch;

describe("a resource's pipeline in the console", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
    // The pages are lazy chunks: load them once, so no test spends its wait on a cold transform.
    await Promise.all(
      (deployments.routes ?? []).map((r) =>
        (r.component as { preload?: () => Promise<unknown> }).preload?.(),
      ),
    );
  }, 120_000);
  beforeEach(() => {
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const method = init?.method ?? "GET";
      if (method !== "GET") {
        const url = new URL(String(input), "http://localhost");
        const path = url.pathname + url.search;
        sent.push({ method, path, body: init?.body ? JSON.parse(String(init.body)) : undefined });
        const body = answer.get(`${method} ${path}`);
        if (body !== undefined) {
          return new Response(JSON.stringify(body), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
      }
      return fetchFixtures(input, init);
    }) as typeof fetch;
  });
  afterEach(async () => {
    cleanup();
    globalThis.fetch = fetchFixtures;
    sent.splice(0);
    answer.clear();
    stub.unmatched.splice(0);
    delete stub.fixtures["/v1/auth/me"];
    stub.fixtures["/v1/auth/me"] = stub.me;
    await refreshSession();
  });

  it("asks who may approve for a yes, with their comment", async () => {
    show(
      "/projects/:projectId/deployments/:deploymentId",
      "/projects/acme-site/deployments/dpl_02",
    );
    const approve = await screen.findByRole("button", { name: "Approve" }, SLOW);
    expect(screen.getByRole("button", { name: "Reject" })).toBeTruthy();
    fireEvent.input(screen.getByLabelText("Comment (optional)"), {
      target: { value: "Checked the migration" },
    });
    answer.set("POST /v1/deployments/dpl_02/approve", { id: "dpl_02" });
    fireEvent.click(approve);
    await waitFor(() => expect(sent).toHaveLength(1), SLOW);
    expect(sent[0]).toEqual({
      method: "POST",
      path: "/v1/deployments/dpl_02/approve",
      body: { comment: "Checked the migration" },
    });
  });

  it("tells who cannot approve why it waits, without the buttons", async () => {
    stub.fixtures["/v1/auth/me"] = {
      ...stub.me,
      workspace: {
        ...stub.me.workspace,
        permissions: stub.me.workspace.permissions.filter((p) => p !== "deployments:approve"),
      },
    };
    await refreshSession();
    show(
      "/projects/:projectId/deployments/:deploymentId",
      "/projects/acme-site/deployments/dpl_02",
    );
    await screen.findByText(/has to say yes before it goes on/, undefined, SLOW);
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Reject" })).toBeNull();
  });

  it("shows its steps, its notes and what it changes from the release before", async () => {
    show(
      "/projects/:projectId/deployments/:deploymentId",
      "/projects/acme-site/deployments/dpl_02",
    );
    await screen.findByText("FEATURE_CHECKOUT", undefined, SLOW);
    expect(screen.getByText("approve")).toBeTruthy();
    expect(screen.getByText(/A snapshot of the volume data/)).toBeTruthy();
    expect(document.body.textContent).toContain("acme/shop:1.4");
    expect(document.body.textContent).toContain("acme/shop:1.5");
  });

  it("shows a new hook's token and secret once, and never in the list", async () => {
    show("/projects/:projectId/deploy-hooks", "/projects/acme-site/deploy-hooks");
    await screen.findAllByText("GitHub Actions", undefined, SLOW);
    fireEvent.click(screen.getAllByRole("button", { name: "New hook" })[0] as HTMLElement);
    fireEvent.input(await screen.findByLabelText("Label"), { target: { value: "Release CI" } });
    answer.set("POST /v1/deployments/deploy-hooks?project=acme-site", {
      id: "dhk_new",
      url: "https://one.acme.test/v1/hooks/deploy/dhk_new",
      token: "odh_token_shown_once",
      secret: "secret_shown_once",
    });
    fireEvent.click(screen.getByRole("button", { name: "Create" }));
    await screen.findByText("Copy the token and the secret now", undefined, SLOW);
    expect(sent[0]).toMatchObject({
      method: "POST",
      path: "/v1/deployments/deploy-hooks?project=acme-site",
      body: {
        label: "Release CI",
        environment: "env_01JC0000000000000000000001",
        allowed_params: ["ref", "commit", "image"],
      },
    });
    expect(document.body.textContent).toContain("odh_token_shown_once");
    expect(document.body.textContent).toContain("secret_shown_once");
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => expect(document.body.textContent).not.toContain("odh_token_shown_once"));
    expect(document.body.textContent).not.toContain("secret_shown_once");
  });
});
