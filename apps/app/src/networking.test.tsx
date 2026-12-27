// @vitest-environment jsdom
// A resource's routes in the console (spec H06): binding a verified domain to a route with a path,
// unbinding one, and a verified domain's HSTS and www/apex settings on the Domains page. Reads
// answer from the fixtures; each write action is recorded with its input.
import "./test/api-stub";

import domains from "@ever-one/plugin-domains";
import { type ResourceRef, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };

const resource: ResourceRef = {
  id: "res_01JC0000000000000000000001",
  project_id: "prj_2",
  environment_id: "env_01",
  environment: "production",
  kind: "app",
  name: "web",
  spec: { routes: [{ name: "web", process: "web", port: "http", auth: { platform: {} } }] },
  labels: {},
  status: { phase: "running" },
} as ResourceRef;

const tab = domains.resourceTabs?.find((t) => t.id === "networking");

function showTab() {
  if (!tab) throw new Error("no networking tab");
  const Tab = tab.component;
  return render(() => <Tab resource={resource} project="acme-site" refetch={() => {}} />);
}

function showDomains() {
  const r = domains.routes?.find((x) => x.path === "/domains");
  if (!r) throw new Error("no /domains route");
  const history = createMemoryHistory();
  history.set({ value: "/domains" });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={r.path} component={r.component} />
    </MemoryRouter>
  ));
}

const sent: { action: string; input: unknown }[] = [];
const WRITES = new Set(["domains.bind", "domains.unbind", "domains.hsts", "domains.redirect"]);
const fetchFixtures = globalThis.fetch;

describe("a resource's routes and a domain's serving settings", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
    const lazies = [tab?.component, ...(domains.routes ?? []).map((r) => r.component)];
    await Promise.all(
      lazies.map((c) => (c as { preload?: () => Promise<unknown> } | undefined)?.preload?.()),
    );
  }, 120_000);
  beforeEach(() => {
    sent.length = 0;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), "http://localhost");
      const action = url.pathname.replace("/v1/actions/", "");
      if (init?.method === "POST" && WRITES.has(action)) {
        sent.push({ action, input: JSON.parse(String(init.body)).input });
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
  });

  it("binds a domain to a route with a path, and unbinds a bound one", async () => {
    showTab();
    await screen.findAllByText("one-web-acme-site.ever.app", undefined, SLOW);
    expect(screen.getByText("Sign-in: platform")).toBeTruthy();
    fireEvent.input(screen.getByLabelText("Bind a domain", { selector: "#bind-web" }), {
      target: { value: "WWW.acme.test" },
    });
    fireEvent.input(screen.getByLabelText("Path (optional)", { selector: "#bind-web-path" }), {
      target: { value: "/shop" },
    });
    const binds = screen.getAllByRole("button", { name: "Bind" });
    fireEvent.click(binds[0] as HTMLElement);
    await waitFor(() =>
      expect(sent).toEqual([
        {
          action: "domains.bind",
          input: {
            name: "www.acme.test",
            resource: resource.id,
            environment: "env_01",
            route: "web",
            path: "/shop",
          },
        },
      ]),
    );
    sent.length = 0;
    fireEvent.click(await screen.findByRole("button", { name: "Unbind shop.acme.com" }));
    await waitFor(() =>
      expect(sent).toEqual([{ action: "domains.unbind", input: { binding: "bnd_01" } }]),
    );
  });

  it("turns a verified domain's HSTS on and sends www on to the apex", async () => {
    showDomains();
    const hsts = await screen.findByRole(
      "switch",
      { name: "HSTS (browsers keep to HTTPS for a year)" },
      SLOW,
    );
    fireEvent.click(hsts);
    await waitFor(() =>
      expect(sent).toEqual([
        { action: "domains.hsts", input: { name: "www.acme.test", on: true } },
      ]),
    );
    sent.length = 0;
    fireEvent.change(screen.getByLabelText("www and apex"), { target: { value: "to-apex" } });
    await waitFor(() =>
      expect(sent).toEqual([
        { action: "domains.redirect", input: { name: "www.acme.test", mode: "to-apex" } },
      ]),
    );
  });
});
