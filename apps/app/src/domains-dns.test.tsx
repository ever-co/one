// @vitest-environment jsdom
// The Domains page's automatic DNS and certificates (spec H06): a connected zone, its records with
// a conflict to confirm, connecting a zone, and the team's certificates with an uploaded one to
// remove. Reads answer from the fixtures; each write action is recorded with its input.
import "./test/api-stub";

import domains from "@ever-one/plugin-domains";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };

function show() {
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

/** The write actions the page sent, with their input. */
const sent: { action: string; input: unknown }[] = [];
const WRITES = new Set([
  "domains.dns-connect",
  "domains.dns-sync",
  "domains.dns-disconnect",
  "domains.dns-replace",
  "domains.certificate-upload",
  "domains.certificate-remove",
]);
const fetchFixtures = globalThis.fetch;

describe("automatic DNS and certificates on the Domains page", () => {
  beforeAll(async () => {
    stub.signedOut = false;
    await refreshSession();
    await Promise.all(
      (domains.routes ?? []).map((r) =>
        (r.component as { preload?: () => Promise<unknown> }).preload?.(),
      ),
    );
  }, 120_000);
  beforeEach(() => {
    sent.length = 0;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), "http://localhost");
      const action = url.pathname.replace("/v1/actions/", "");
      if (init?.method === "POST" && WRITES.has(action)) {
        sent.push({ action, input: JSON.parse(String(init.body)).input });
        return new Response(JSON.stringify({ written: 1, removed: 0 }), {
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

  it("shows a zone's records and confirms replacing the one in the way", async () => {
    show();
    await screen.findByText("acme.test", undefined, SLOW);
    expect(screen.getByText("Connected")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Records" }));
    await screen.findByText("Waiting on a conflict", undefined, SLOW);
    expect(screen.getByText("in the way: 198.51.100.7")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Replace it" }));
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Replace" }));
    await waitFor(() =>
      expect(sent).toEqual([{ action: "domains.dns-replace", input: { record: "dnp_01-01" } }]),
    );
  });

  it("connects a zone with its provider and token, the zone in lower case", async () => {
    show();
    await screen.findByText("acme.test", undefined, SLOW);
    fireEvent.change(screen.getByLabelText("Provider"), { target: { value: "hetzner" } });
    fireEvent.input(screen.getByLabelText("Zone"), { target: { value: "Example.COM" } });
    fireEvent.input(screen.getByLabelText("Token"), { target: { value: "t0ken" } });
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    await waitFor(() =>
      expect(sent).toEqual([
        {
          action: "domains.dns-connect",
          input: { provider: "hetzner", zone: "example.com", token: "t0ken" },
        },
      ]),
    );
  });

  it("lists the certificates and removes only an uploaded one", async () => {
    show();
    await screen.findByText("Issued by Ever One", undefined, SLOW);
    expect(screen.getByText("Uploaded")).toBeTruthy();
    const removes = screen.getAllByRole("button", { name: "Remove" });
    expect(removes).toHaveLength(1);
    fireEvent.click(removes[0] as HTMLElement);
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Remove" }));
    await waitFor(() =>
      expect(sent).toEqual([
        { action: "domains.certificate-remove", input: { host: "shop.acme.test" } },
      ]),
    );
  });
});
