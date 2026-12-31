// @vitest-environment jsdom
import "./test/api-stub";
import { createHash, generateKeyPairSync, webcrypto } from "node:crypto";
import plugin from "@ever-one/plugin-app-document";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, within } from "@solidjs/testing-library";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

const fixtures = globalThis.fetch;
const who = stub.fixtures["/v1/auth/me"];
const actions = "/v1/actions/app-document.signers.";
const writes: { name: string; input: Record<string, string> }[] = [];
const example = generateKeyPairSync("ec", { namedCurve: "prime256v1" }).publicKey;
const pem = example.export({ type: "spki", format: "pem" }).toString().trim();
const digest = createHash("sha256")
  .update(example.export({ type: "spki", format: "der" }))
  .digest("hex");
const signer = {
  name: "Orchard",
  fingerprint: `sha256:${digest}`,
  state: "active",
  valid_from: "2026-01-01T00:00:00Z",
  valid_until: "2099-01-01T00:00:00Z",
};
const slow = { timeout: 15000 };

async function show(admin: boolean) {
  stub.fixtures["/v1/auth/me"] = {
    ...stub.me,
    workspace: {
      ...stub.me.workspace,
      permissions: admin ? ["app-document:read", "app-document:sign_trust"] : ["app-document:read"],
    },
  };
  await refreshSession();
  const route = plugin.routes?.find((r) => r.path === "/settings/app-publishers");
  if (!route) throw new Error("Missing publisher route");
  const history = createMemoryHistory();
  history.set({ value: route.path });
  render(() => (
    <MemoryRouter history={history}>
      <Route path={route.path} component={route.component} />
    </MemoryRouter>
  ));
  await screen.findByText("Orchard", undefined, slow);
}
beforeEach(() => {
  vi.stubGlobal("crypto", webcrypto);
  stub.signedOut = false;
  writes.length = 0;
  globalThis.fetch = (async (request: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(request), "http://localhost").pathname;
    if (path.startsWith(actions) && init?.method === "POST") {
      const name = path.slice(actions.length);
      const input = JSON.parse(String(init.body)).input;
      if (name === "list") return Response.json({ signers: [signer], next: null });
      writes.push({ name, input });
      return Response.json({ changed: true });
    }
    return fixtures(request, init);
  }) as typeof fetch;
});
afterEach(() => {
  cleanup();
  globalThis.fetch = fixtures;
  stub.fixtures["/v1/auth/me"] = who;
  vi.unstubAllGlobals();
});

it("shows a read-only list without management permission", async () => {
  await show(false);
  expect(screen.getByText(signer.fingerprint)).toBeTruthy();
  expect(screen.queryByRole("button", { name: /Approve a publisher|Withdraw/ })).toBeNull();
  expect(writes).toEqual([]);
}, 30000);

it("requires a matching public key and full fingerprint before sending the reviewed workspace", async () => {
  await show(true);
  fireEvent.click(screen.getByRole("button", { name: "Approve a publisher" }));
  const dialog = within(await screen.findByRole("dialog"));
  const type = (label: string, value: string) =>
    fireEvent.input(dialog.getByLabelText(label), { target: { value } });
  type("Publisher name", "New publisher");
  type("Public key (PEM)", pem);
  type("End date (UTC)", "2098-01-01");
  type("SHA-256 fingerprint", "0".repeat(64));
  const submit = dialog.getByRole("button", { name: "Approve publisher" });
  fireEvent.click(submit);
  await dialog.findByRole("alert", undefined, slow);
  expect(writes).toEqual([]);
  type("SHA-256 fingerprint", digest);
  fireEvent.click(submit);
  await screen.findByText("Publisher approval saved.", undefined, slow);
  expect(writes).toEqual([
    {
      name: "add",
      input: expect.objectContaining({
        workspace_id: stub.me.workspace.id,
        name: "New publisher",
        public_key: pem,
        fingerprint: digest,
        valid_until: "2098-01-01T00:00:00Z",
      }),
    },
  ]);
}, 30000);

it("closes a pending decision on a workspace switch", async () => {
  await show(true);
  fireEvent.click(screen.getByRole("button", { name: "Withdraw approval for Orchard" }));
  await screen.findByRole("dialog");
  stub.fixtures["/v1/auth/me"] = {
    ...stub.me,
    workspace: {
      ...stub.me.workspace,
      id: "wks_other",
      permissions: ["app-document:read", "app-document:sign_trust"],
    },
  };
  await refreshSession();
  await screen.findByText("Orchard", undefined, slow);
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(writes).toEqual([]);
}, 30000);

it("shows the digest and waits for a decision before withdrawing it", async () => {
  await show(true);
  const open = () =>
    fireEvent.click(screen.getByRole("button", { name: "Withdraw approval for Orchard" }));
  open();
  const dialog = within(await screen.findByRole("dialog"));
  expect(dialog.getByText(signer.fingerprint)).toBeTruthy();
  fireEvent.click(dialog.getByRole("button", { name: "Cancel" }));
  expect(writes).toEqual([]);
  open();
  fireEvent.click(
    within(await screen.findByRole("dialog")).getByRole("button", { name: "Withdraw approval" }),
  );
  await screen.findByText("Publisher withdrawn. Running Apps are unchanged.", undefined, slow);
  expect(writes).toEqual([
    {
      name: "withdraw",
      input: { workspace_id: stub.me.workspace.id, fingerprint: signer.fingerprint },
    },
  ]);
}, 30000);
