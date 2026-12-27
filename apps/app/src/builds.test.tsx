// @vitest-environment jsdom
// Image builds in the console (spec 032 / H11): on a resource's Build tab, the detector's preview,
// a build started and a deploy of what it built (detect → build → deploy); a running build's page,
// which follows its log and cancels it; and the image registries page, which adds a registry with
// its credential, tests it and reads a repository's tags.
import "./test/api-stub";

import builds from "@ever-one/plugin-builds";
import { type ResourceRef, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import type { Component } from "solid-js";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };
const WEB = "res_01JC0000000000000000000001";

const web: ResourceRef = {
  id: WEB,
  project_id: "prj_1",
  environment_id: "env_prod",
  environment: "production",
  kind: "app",
  name: "web",
  spec: { build: { strategy: "detect" } },
  labels: {},
  status: { phase: "ready" },
};

/** Each request the pages send, with its body; answers for the ones that are not reads. */
const sent: { method: string; path: string; body: unknown }[] = [];
const answers = new Map<string, unknown>();
const fetchFixtures = globalThis.fetch;

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": status < 400 ? "application/json" : "application/problem+json" },
  });
}

/** Where the router is, after a page navigated. */
let history = createMemoryHistory();

function showTab() {
  const tab = builds.resourceTabs?.find((t) => t.id === "build");
  if (!tab) throw new Error("no Build tab");
  const Tab = tab.component as Component<{
    resource: ResourceRef;
    project: string;
    refetch: () => void;
  }>;
  history = createMemoryHistory();
  history.set({ value: "/tab" });
  return render(() => (
    <MemoryRouter history={history}>
      <Route
        path="/tab"
        component={() => <Tab resource={web} project="acme-site" refetch={() => {}} />}
      />
      <Route path="*rest" component={() => <p>elsewhere</p>} />
    </MemoryRouter>
  ));
}

function show(path: string, url: string) {
  const r = builds.routes?.find((x) => x.path === path);
  if (!r) throw new Error(`no route ${path}`);
  history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={r.path} component={r.component} />
    </MemoryRouter>
  ));
}

describe("image builds in the console", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
    await Promise.all(
      [...(builds.routes ?? []), ...(builds.resourceTabs ?? [])].map((r) =>
        (r.component as { preload?: () => Promise<unknown> }).preload?.(),
      ),
    );
  }, 120_000);
  beforeEach(() => {
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const method = init?.method ?? "GET";
      const url = new URL(String(input), "http://localhost");
      const path = url.pathname + url.search;
      sent.push({ method, path, body: init?.body ? JSON.parse(String(init.body)) : undefined });
      const answer = answers.get(`${method} ${path}`) ?? answers.get(`${method} ${url.pathname}`);
      if (answer !== undefined) {
        return answer instanceof stub.Answer ? json(answer.status, answer.body) : json(200, answer);
      }
      if (method !== "GET") return json(200, {});
      return fetchFixtures(input, init);
    }) as typeof fetch;
  });
  afterEach(() => {
    cleanup();
    globalThis.fetch = fetchFixtures;
    sent.splice(0);
    answers.clear();
    stub.unmatched.splice(0);
  });
  const writes = () => sent.filter((c) => c.method !== "GET");

  it("previews detection, builds the resource, and deploys what it built", async () => {
    answers.set("POST /v1/builds/detect", {
      resource: WEB,
      commit: "4f2a9c1e0b7d3a5f6c8e9d0a1b2c3d4e5f607182",
      strategy: "detect",
      analysis: { framework: "next", port: 3000, plan: { language: "node", start: "npm start" } },
      dockerfile: "FROM node:24-bookworm-slim\nCMD npm start\n",
      dockerfile_error: null,
      generator_revision: 3,
    });
    answers.set("POST /v1/builds", {
      ...(stub.fixtures["/v1/builds/bld_2"] as object),
      id: "bld_3",
      status: "queued",
    });
    answers.set(`POST /v1/deployments/resources/${WEB}`, {
      deployment: { id: "dep_9", status: "pending" },
      program: "prg_9",
      queued: false,
    });
    showTab();
    // The tab shows the resource's strategy and its builds.
    await screen.findByText("Deploy 4f2a9c1", undefined, SLOW);
    expect(screen.getByText("Detected")).toBeTruthy();

    // detect: the preview reads the source and shows the Dockerfile the build writes.
    fireEvent.click(screen.getByRole("button", { name: "Preview detection" }));
    await screen.findByText("Dockerfile the detect strategy builds", undefined, SLOW);
    expect(screen.getByText("node")).toBeTruthy();
    expect(screen.getByText("npm start")).toBeTruthy();
    expect(writes()[0]).toEqual({
      method: "POST",
      path: "/v1/builds/detect",
      body: { resource: WEB },
    });

    // build: without the cache when asked, then to the build's page.
    fireEvent.click(screen.getByRole("switch", { name: /Build without the cache/ }));
    fireEvent.click(screen.getByRole("button", { name: "Build now" }));
    await waitFor(() => expect(history.get()).toBe("/builds/bld_3"));
    expect(writes()[1]).toEqual({
      method: "POST",
      path: "/v1/builds",
      body: { resource: WEB, no_cache: true },
    });
    cleanup();

    // deploy: the latest build's commit, which the pipeline reuses rather than builds again.
    showTab();
    fireEvent.click(await screen.findByRole("button", { name: "Deploy 4f2a9c1" }, SLOW));
    await waitFor(() => expect(history.get()).toBe("/projects/acme-site/deployments/dep_9"));
    expect(writes().at(-1)).toEqual({
      method: "POST",
      path: `/v1/deployments/resources/${WEB}`,
      body: { commit: "4f2a9c1e0b7d3a5f6c8e9d0a1b2c3d4e5f607182" },
    });
  });

  it("says why the source could not be read", async () => {
    answers.set(
      "POST /v1/builds/detect",
      new stub.Answer(422, {
        type: "urn:ever-one:invalid",
        title: "Invalid",
        status: 422,
        detail: "the resource has no Git source",
      }),
    );
    showTab();
    fireEvent.click(await screen.findByRole("button", { name: "Preview detection" }, SLOW));
    await screen.findByText("The source could not be read", undefined, SLOW);
    expect(screen.getByText(/no Git source/)).toBeTruthy();
  });

  it("follows a running build's log and cancels the build", async () => {
    show("/builds/:buildId", "/builds/bld_2");
    await screen.findByText("#1 [internal] load build definition from Dockerfile", undefined, SLOW);
    const logReads = () => sent.filter((c) => c.path.startsWith("/v1/builds/bld_2/logs"));
    expect(logReads()[0]?.path).toBe("/v1/builds/bld_2/logs?after=0&limit=1000");
    // While it runs, the log is read again after the last line held.
    await waitFor(
      () =>
        expect(logReads().map((c) => c.path)).toContain("/v1/builds/bld_2/logs?after=1&limit=1000"),
      { timeout: 6_000 },
    );
    // The line read twice shows once.
    expect(screen.getAllByText("#1 [internal] load build definition from Dockerfile")).toHaveLength(
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "Cancel build" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("Only this build stops");
    fireEvent.click(screen.getAllByRole("button", { name: "Cancel build" }).at(-1) as HTMLElement);
    await waitFor(() =>
      expect(writes()).toEqual([{ method: "POST", path: "/v1/builds/bld_2/cancel", body: {} }]),
    );
  });

  it("shows an ended build's images, signature and SBOM, with no cancel", async () => {
    show("/builds/:buildId", "/builds/bld_1");
    await screen.findByText("registry.ever.test/acme/web@sha256:0a1b2c3d4e5f", undefined, SLOW);
    expect(screen.getByText("212 packages (spdx-json)")).toBeTruthy();
    expect(screen.getByText("Succeeded")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Cancel build" })).toBeNull();
  });

  it("adds a registry with its credential, tests it, and reads a repository's tags", async () => {
    answers.set(
      "POST /v1/registry/registries",
      new stub.Answer(201, { id: "reg_new", name: "ci", flavour: "harbor" }),
    );
    answers.set("POST /v1/registry/registries/reg_ghcr/test", {
      registry: "reg_ghcr",
      ok: false,
      reason: "credential_refused",
      detail: "denied: requested access to the resource is denied",
    });
    answers.set("GET /v1/registry/registries/reg_ghcr/tags", {
      registry: "reg_ghcr",
      repository: "team/app",
      tags: ["1.0.0", "latest"],
      next: null,
    });
    show("/settings/image-registries", "/settings/image-registries");
    await screen.findByText("acme on GHCR", undefined, SLOW);
    expect(screen.getByText("Stored for acme-bot")).toBeTruthy();
    expect(screen.getByText("Managed by One")).toBeTruthy();
    // One's own registry cannot be tested or removed here.
    expect(screen.queryByRole("button", { name: "Remove Ever One" })).toBeNull();

    fireEvent.click(screen.getAllByRole("button", { name: "Add registry" })[0] as HTMLElement);
    const form = await screen.findByRole("dialog");
    fireEvent.input(screen.getByLabelText("Name"), { target: { value: "ci" } });
    fireEvent.change(screen.getByLabelText("Kind"), { target: { value: "harbor" } });
    fireEvent.input(screen.getByLabelText("Host"), { target: { value: "harbor.acme.test" } });
    fireEvent.input(screen.getByLabelText("Username"), { target: { value: "robot$ci" } });
    const password = screen.getByLabelText("Password or token") as HTMLInputElement;
    expect(password.type).toBe("password");
    fireEvent.input(password, { target: { value: "s3cret-token" } });
    fireEvent.click(within(form).getByRole("button", { name: "Add registry" }));
    await waitFor(() => expect(writes()).toHaveLength(1));
    expect(writes()[0]).toEqual({
      method: "POST",
      path: "/v1/registry/registries",
      body: {
        name: "ci",
        provider: "oci",
        flavour: "harbor",
        endpoint: "harbor.acme.test",
        default_push: false,
        allow_delete: false,
        credential: { username: "robot$ci", password: "s3cret-token" },
      },
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    // The password is never shown back.
    expect(document.body.textContent).not.toContain("s3cret-token");

    fireEvent.click(screen.getByRole("button", { name: "Test acme on GHCR" }));
    await screen.findByText(/The registry refused the credential\./, undefined, SLOW);

    fireEvent.click(screen.getByRole("button", { name: "Tags in acme on GHCR" }));
    fireEvent.input(await screen.findByLabelText("Repository"), {
      target: { value: "team/app" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Show tags" }));
    await screen.findByText("latest", undefined, SLOW);
    expect(sent.map((c) => c.path)).toContain(
      "/v1/registry/registries/reg_ghcr/tags?repository=team%2Fapp&limit=100",
    );
  });

  it("refuses a repository name the server would refuse, without asking it", async () => {
    show("/settings/image-registries", "/settings/image-registries");
    fireEvent.click(await screen.findByRole("button", { name: "Tags in acme on GHCR" }, SLOW));
    fireEvent.input(await screen.findByLabelText("Repository"), {
      target: { value: "Team/App" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Show tags" }));
    await screen.findByText(/Lower-case letters and digits/);
    expect(sent.some((c) => c.path.includes("/tags"))).toBe(false);
  });
});
