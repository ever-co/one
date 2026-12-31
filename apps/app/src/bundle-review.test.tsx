// @vitest-environment jsdom
import "./test/api-stub";
import deployments from "@ever-one/plugin-deployments";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

const previous = stub.fixtures["/v1/auth/me"];
const workspace = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const detail = "/projects/:projectId/deployments/:deploymentId";
const placement = "/v1/deployments/resources/res_service/bundle/review";
const request = "/v1/approvals/inbox/apr_notes";
const digest = (letter: string) => `sha256:${letter.repeat(64)}`;
const host = "notes.apps.example.com";
const deployment = {
  ...(stub.fixtures["/v1/deployments/dpl_1"] as Record<string, unknown>),
  id: "dpl_bundle",
  target: "tgt_1",
  resourceId: "res_service",
  releaseId: "rel_1",
  status: "deploying",
  env: "development",
  gitRef: null,
  renderId: null,
  commit: null,
  url: null,
  readyAt: null,
  triggerDetail: { private_app: true },
  provisioning: { status: "not-applicable" },
};
const review = {
  status: "review",
  rights: ["Workspace members can open notes."],
  confirmation: "pending",
  deployment: deployment.id,
  hash: digest("b"),
  selection: {
    workspace_id: workspace,
    resource: deployment.resourceId,
    target: deployment.target,
    publisher: digest("a"),
    source: "https://github.com/acme/notes/releases/tag/v1",
    attachment: digest("e"),
    package: `registry.example.com/notes@${digest("c")}`,
  },
  proposal: {
    name: "notes",
    publisher: digest("a"),
    package: digest("c"),
    envelope: digest("e"),
    image: `registry.example.com/web@${digest("d")}`,
    gateway: { gateway: "gtw_1" },
    targetKind: "node",
    route: { host, target: deployment.target, rights: [], access: { default: "members" } },
  },
};
const rights = {
  kind: "app.rights",
  state: "pending",
  title: "Grant access to notes",
  id: "apr_notes",
  version: 2,
  environment_id: "env_1",
  payload_hash: digest("f"),
  bound_to: digest("c"),
  expires_at: "2099-01-01T00:00:00Z",
  payload: {
    host,
    gateway: "gtw_1",
    target: deployment.target,
    wider: ["Members can open this App."],
    envelope: digest("e"),
  },
  facts: { environment: "development", resource: "res_service" },
};
const slow = { timeout: 15000 };
const subject = {
  workspace_id: workspace,
  deployment: deployment.id,
  resource: deployment.resourceId,
};
const record = {
  subject,
  package: review.proposal.package,
  placement_hash: review.hash,
  rights_hash: digest("7"),
};
const purpose = "<strong>Read notes</strong>";
const grants = ["deployments:read", "deployments:create", "approvals:read", "app-gateway:manage"];

afterEach(() => {
  cleanup();
  stub.fixtures["/v1/auth/me"] = previous;
  vi.unstubAllGlobals();
});

async function session(permissions = grants, id = workspace) {
  stub.signedOut = false;
  stub.fixtures["/v1/auth/me"] = {
    ...stub.me,
    workspace: { ...stub.me.workspace, id, permissions },
  };
  await refreshSession();
}

async function show(
  path: string,
  data: {
    stage?: string;
    changed?: boolean;
    permissions?: string[];
    stale?: boolean;
    otherPage?: boolean;
    otherReceipt?: boolean;
  } = {},
) {
  const original = globalThis.fetch;
  const sent: Record<string, unknown>[] = [];
  const ok = (body: unknown) => Response.json(body);
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), "http://localhost");
    if (url.pathname === "/v1/deployments/dpl_bundle") return ok(deployment);
    if (url.pathname === "/v1/app-studio/rights") {
      sent.push(JSON.parse(String(init?.body)));
      return ok({
        ...record,
        placement_hash: data.otherPage ? digest("1") : record.placement_hash,
        seen: false,
        lines: [{ sentence: review.rights[0], purposes: [purpose] }],
      });
    }
    if (url.pathname === "/v1/app-studio/rights/seen") {
      sent.push(JSON.parse(String(init?.body)));
      return ok({
        ...record,
        seen: true,
        rights_hash: data.otherReceipt ? digest("2") : record.rights_hash,
      });
    }
    if (url.pathname === placement) {
      const body = JSON.parse(String(init?.body));
      sent.push(body);
      if (body.decision === "review")
        return ok({
          ...review,
          confirmation: data.stage ?? "pending",
          deployment: data.changed ? "other" : deployment.id,
        });
      return ok({
        deployment: deployment.id,
        status: body.decision === "confirm" ? "confirmed" : "revoked",
      });
    }
    if (url.pathname === "/v1/approvals/inbox")
      return ok({ items: sent.length ? [] : [rights], next: null });
    if (url.pathname === request) {
      if (init?.method === "POST") {
        const body = JSON.parse(String(init.body));
        sent.push(body);
        return ok({ ...rights, state: body.decision === "approve" ? "approved" : "rejected" });
      }
      return ok({ ...rights, version: data.stale ? 3 : 2 });
    }
    return original(input, init);
  });
  await session(data.permissions);
  const route = deployments.routes?.find((r) => r.path === path);
  if (!route) throw new Error("Missing deployment route");
  const history = createMemoryHistory();
  history.set({ value: path === detail ? "/projects/acme-site/deployments/dpl_bundle" : path });
  render(() => (
    <MemoryRouter history={history}>
      <Route path={path} component={route.component} />
    </MemoryRouter>
  ));
  const name = path === detail ? "Review placement" : "Review permissions";
  fireEvent.click(await screen.findByRole("button", { name }, slow));
  return sent;
}

it("confirms only the rendered proposal after matching the CLI fingerprint", async () => {
  const sent = await show(detail);
  const box = within(await screen.findByRole("dialog"));
  expect(box.getByText(host)).toBeTruthy();
  expect(screen.getByText("ever one deployments get dpl_bundle")).toBeTruthy();
  expect(box.getByText(review.rights[0] ?? "")).toBeTruthy();
  const confirm = box.getByRole("button", { name: "Confirm placement" }) as HTMLButtonElement;
  const field = box.getByLabelText("Publisher fingerprint");
  fireEvent.input(field, { target: { value: digest("d") } });
  expect(confirm.disabled).toBe(true);
  expect(sent).toHaveLength(1);
  fireEvent.input(field, { target: { value: digest("a") } });
  expect(confirm.disabled).toBe(false);
  fireEvent.click(confirm);
  await screen.findByText(/Placement confirmed/);
  expect(sent[1]).toEqual({
    workspace_id: workspace,
    deployment: deployment.id,
    decision: "confirm",
    hash: review.hash,
    publisher: review.proposal.publisher,
  });
}, 30000);

it("records the displayed access list only and shows the author's words as text", async () => {
  const sent = await show(detail, { permissions: [...grants, "app-studio:read"] });
  const box = within(await screen.findByRole("dialog"));
  fireEvent.click(box.getByRole("button", { name: "Check access record" }));
  expect(await box.findByText(purpose)).toBeTruthy();
  expect(box.getByText("In the App author's words")).toBeTruthy();
  expect(box.queryByText("Read notes")).toBeNull();
  expect(sent[1]).toEqual(subject);
  fireEvent.click(box.getByRole("button", { name: "Mark as read" }));
  await box.findByText("You marked this access list as read.");
  expect(sent[2]).toEqual(record);
  expect(sent).toHaveLength(3);
  expect(
    (box.getByRole("button", { name: "Confirm placement" }) as HTMLButtonElement).disabled,
  ).toBe(true);
  expect(box.queryByRole("button", { name: "Mark as read" })).toBeNull();
}, 30000);

it.each(["otherPage", "otherReceipt"])(
  "refuses a stale access response at %s",
  async (mode) => {
    const sent = await show(detail, { permissions: [...grants, "app-studio:read"], [mode]: true });
    const box = within(await screen.findByRole("dialog"));
    fireEvent.click(box.getByRole("button", { name: "Check access record" }));
    if (mode === "otherReceipt")
      fireEvent.click(await box.findByRole("button", { name: "Mark as read" }));
    await box.findByText(/Could not verify/);
    expect(box.queryByRole("button", { name: "Mark as read" })).toBeNull();
    expect(box.queryByText("You marked this access list as read.")).toBeNull();
    expect(sent).toHaveLength(mode === "otherReceipt" ? 3 : 2);
  },
  30000,
);

it("withdraws an existing confirmation without sending new pins", async () => {
  const sent = await show(detail, { stage: "confirmed" });
  fireEvent.click(await screen.findByRole("button", { name: "Withdraw confirmation" }));
  await screen.findByText(/Confirmation withdrawn/);
  expect(sent[1]).toEqual({
    workspace_id: workspace,
    deployment: deployment.id,
    decision: "revoke",
  });
}, 30000);

it("rejects a response for a different deployment", async () => {
  const sent = await show(detail, { changed: true });
  await screen.findByText(/No placement is available/);
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(sent).toHaveLength(1);
}, 30000);

it("closes a pending review when the team changes", async () => {
  const sent = await show(detail);
  await screen.findByRole("dialog");
  await session(grants, "01ARZ3NDEKTSV4RRFFQ69G5FAA");
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(sent).toHaveLength(1);
}, 30000);

it.each(["approve", "reject"])(
  "binds a %s decision to the exact rights request",
  async (decision) => {
    const sent = await show("/approvals");
    const box = within(await screen.findByRole("dialog"));
    expect(box.getByText(rights.payload.wider[0] ?? "")).toBeTruthy();
    fireEvent.click(
      box.getByRole("button", { name: decision === "approve" ? "Grant permissions" : "Reject" }),
    );
    await screen.findByText(/App permissions for notes/);
    expect(sent).toEqual([
      { decision, version: 2, payload_hash: rights.payload_hash, bound_to: rights.bound_to },
    ]);
  },
  30000,
);

it("does not allow a decision on a changed version", async () => {
  const sent = await show("/approvals", { stale: true });
  await screen.findByText(/Could not load this request/);
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(sent).toHaveLength(0);
}, 30000);

it("offers no gateway decision without permission", async () => {
  const sent = await show("/approvals", { permissions: ["approvals:read"] });
  const box = within(await screen.findByRole("dialog"));
  expect(box.queryByRole("button", { name: "Grant permissions" })).toBeNull();
  expect(box.queryByRole("button", { name: "Reject" })).toBeNull();
  expect(sent).toHaveLength(0);
}, 30000);
