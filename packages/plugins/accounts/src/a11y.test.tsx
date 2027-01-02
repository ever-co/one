// @vitest-environment jsdom
// The accounts screens run through axe-core like the kit's own check (spec 007 decision 4), and
// operable from the keyboard alone: every control is a native link or button with a name, none
// taken out of the tab order. Colour contrast is left out because jsdom computes no styles; the
// design tokens are checked for contrast in `@ever-one/tokens`.
import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import axe from "axe-core";
import type { JSX } from "solid-js";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import AccountCard from "./account-card";
import AdoptAction from "./adopt";
import ImportAction from "./import-action";
import AccountsPage from "./pages/accounts";
import ImportPage from "./pages/import";
import { connection, importView, planDoc, providers } from "./test/fixtures";
import { Answer, calls, routes, signedIn } from "./test/stub";

vi.setConfig({ testTimeout: 30_000 });
document.elementFromPoint ??= () => null;
document.elementsFromPoint ??= () => [];

async function violations(root: Element): Promise<string[]> {
  const result = await axe.run(root, {
    rules: {
      "color-contrast": { enabled: false },
      region: { enabled: false },
      // Measures text on a canvas, which jsdom has none of: it cannot run here.
      "label-content-name-mismatch": { enabled: false },
    },
  });
  const failed = result.incomplete.flatMap((r) =>
    r.error ? [`${r.id} could not run: ${r.error.message}`] : [],
  );
  return [
    ...failed,
    ...result.violations.flatMap((v) =>
      v.nodes.map((n) => `${v.id}: ${n.target.join(" ")} — ${v.help}`),
    ),
  ];
}

/** Every focusable control: a link with an address or a button, named, in the tab order. */
function keyboardProblems(root: Element): string[] {
  const out: string[] = [];
  for (const el of root.querySelectorAll("a, button, [tabindex], [role='button']")) {
    // A dialog's focus-trap sentinels (Kobalte's) send focus back inside; they are not controls.
    if (el.hasAttribute("data-focus-trap")) continue;
    const name = (el.getAttribute("aria-label") ?? el.textContent ?? "").trim();
    if (el.tagName === "A" && !el.getAttribute("href"))
      out.push(`a link without an address: ${name}`);
    // Kobalte's tab triggers are buttons with a roving tab index: one of them is in the order.
    const tab = el.getAttribute("role") === "tab";
    if (el.tagName !== "A" && el.tagName !== "BUTTON" && el.getAttribute("tabindex") !== "0") {
      if (!el.matches("[role='tabpanel'], [role='dialog']")) {
        out.push(`not a native control: ${el.outerHTML.slice(0, 80)}`);
      }
    }
    if (
      el.getAttribute("tabindex") === "-1" &&
      !tab &&
      !el.matches("[role='tabpanel'], [role='dialog']")
    ) {
      out.push(`out of the tab order: ${name}`);
    }
    if (!name && !el.matches("[role='tabpanel'], [role='dialog']")) {
      out.push(`a control without a name: ${el.outerHTML.slice(0, 80)}`);
    }
  }
  return out;
}

function mount(path: string, url: string, view: () => JSX.Element) {
  const history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <main>
      <MemoryRouter history={history}>
        <Route path={path} component={view} />
      </MemoryRouter>
    </main>
  ));
}

async function judged(...roots: Element[]) {
  for (const root of roots) {
    expect(await violations(root)).toEqual([]);
    expect(keyboardProblems(root)).toEqual([]);
  }
}

beforeAll(async () => {
  document.documentElement.lang = "en";
  routes.set("GET /v1/auth/me", signedIn(["accounts:read", "accounts:connect", "accounts:import"]));
  await refreshSession();
});

afterEach(() => {
  cleanup();
  calls.length = 0;
  for (const key of [...routes.keys()]) if (key !== "GET /v1/auth/me") routes.delete(key);
});

const PLACE = { kind: "account.fake", id: "acc_c1", name: "prod" };

describe("the accounts screens, accessible", () => {
  it("the one-time preview's token field and inventory", async () => {
    routes.set("GET /v1/accounts/providers", {
      ...providers,
      previews: [{ id: "hetzner", title: "Hetzner Cloud" }],
    });
    routes.set("GET /v1/accounts", { accounts: [], next: null });
    routes.set("GET /v1/discovery/sources", { sources: [] });
    routes.set("POST /v1/accounts/preview", {
      provider: "hetzner",
      mode: "preview",
      items: [{ kind: "cloud.server", id: "1", name: "test", facts: { status: "running" } }],
    });
    mount("/accounts", "/accounts", AccountsPage);
    fireEvent.click(await screen.findByRole("button", { name: "Preview Hetzner Cloud" }));
    const dialog = await screen.findByRole("dialog");
    const token = within(dialog).getByLabelText("Read-only project token");
    await judged(dialog);
    fireEvent.input(token, { target: { value: "synthetic" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Preview servers" }));
    await within(dialog).findByText("1 server in this project");
    await judged(dialog);
  });

  it("the list, and the connect dialog with a provider's fields", async () => {
    routes.set("GET /v1/accounts/providers", providers);
    routes.set("GET /v1/accounts", { accounts: [connection()], next: null });
    routes.set("GET /v1/discovery/sources", { sources: [] });
    const { container } = mount("/accounts", "/accounts", AccountsPage);
    await screen.findByRole("link", { name: "prod" });
    expect(container.querySelectorAll("h1")).toHaveLength(1);
    await judged(container);
    fireEvent.click(screen.getByRole("button", { name: "Connect an account" }));
    const dialog = await screen.findByRole("dialog");
    await within(dialog).findByRole("button", { name: /Fake provider/ });
    await judged(dialog);
    fireEvent.click(within(dialog).getByRole("button", { name: /A cloud/ }));
    await within(dialog).findByRole("tab", { name: "Key pair" });
    await judged(dialog);
  });

  it("the connect dialog's refusal and its result, and the Disconnect confirmation", async () => {
    routes.set("GET /v1/accounts/providers", providers);
    routes.set("GET /v1/accounts", { accounts: [connection()], next: null });
    routes.set("GET /v1/discovery/sources", { sources: [] });
    let tries = 0;
    routes.set("POST /v1/accounts", () => {
      tries += 1;
      return tries === 1
        ? new Answer(422, {
            title: "credential_refused",
            status: 422,
            detail: "credential_refused: the provider said 401",
          })
        : new Answer(201, connection());
    });
    mount("/accounts", "/accounts", AccountsPage);
    await screen.findByRole("link", { name: "prod" });
    fireEvent.click(screen.getByRole("button", { name: "Connect an account" }));
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /Fake provider/ }));
    fireEvent.input(within(dialog).getByLabelText("API token"), {
      target: { value: "tok-not-a-real-token" },
    });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await within(dialog).findByText("The provider refused the credential");
    await judged(dialog);
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await within(dialog).findByText("What it reads");
    await judged(dialog);
    fireEvent.keyDown(document.activeElement ?? dialog, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    const trigger = await screen.findByRole("button", { name: "Actions for prod" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "Enter" });
    const item = await screen.findByRole("menuitem", { name: "Disconnect" });
    fireEvent.pointerDown(item, { pointerType: "mouse" });
    fireEvent.pointerUp(item, { pointerType: "mouse" });
    fireEvent.click(item);
    const confirm = await screen.findByRole("dialog");
    await within(confirm).findByRole("button", { name: "Disconnect" });
    await judged(confirm);
  });

  it("the account's card and the actions on its server and project", async () => {
    routes.set("GET /v1/accounts/providers", providers);
    routes.set(
      "GET /v1/accounts/acc_c1",
      connection({ state: "degraded", kinds_missing: ["dns.zone"] }),
    );
    const server = {
      id: "dsi_s1",
      kind: "cloud.server",
      key: "cloud.server:4242",
      name: "web-1",
      attrs: {},
      gone_at: null,
    };
    const project = {
      ...server,
      id: "dsi_p1",
      kind: "app.project",
      key: "app.project:web",
      name: "web",
    };
    const { container } = mount("/discovery/:kind/:id", "/discovery/account.fake/acc_c1", () => (
      <>
        <h1>Found on prod</h1>
        <AccountCard place={PLACE} />
        <AdoptAction item={server} place={PLACE} />
        <AdoptAction item={{ ...server, attrs: { one_node: "srv_9" } }} place={PLACE} />
        <ImportAction item={project} place={PLACE} />
      </>
    ));
    await screen.findByText("Acme prod");
    await judged(container);
  });

  it("the adopt sheet, both ways, and the command it shows", async () => {
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, {
        adoption: { id: "asl_1", state: "waiting_link" },
        install: { docker: "docker run x", binary: "b", node: "n" },
      }),
    );
    routes.set("GET /v1/accounts/adoptions/asl_1", { id: "asl_1", state: "waiting_link" });
    const item = {
      id: "dsi_s1",
      kind: "cloud.server",
      key: "cloud.server:4242",
      name: "web-1",
      attrs: {},
      gone_at: null,
    };
    mount("/x", "/x", () => <AdoptAction item={item} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    await judged(sheet);
    fireEvent.click(within(sheet).getByRole("tab", { name: "Over SSH" }));
    await within(sheet).findByLabelText("Private key");
    await judged(sheet);
    fireEvent.click(within(sheet).getByRole("tab", { name: "Paste a command" }));
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    await within(sheet).findByText("docker run x");
    await judged(sheet);
  });

  it("an import's page with its plan, and a new import", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView({ plan: planDoc() }));
    const first = mount("/accounts/imports/:id", "/accounts/imports/aim_1", ImportPage);
    await screen.findByRole("button", { name: "Import and deploy" });
    expect(first.container.querySelectorAll("h1")).toHaveLength(1);
    await judged(first.container);
    first.unmount();
    const second = mount("/accounts/imports/new", "/accounts/imports/new", ImportPage);
    await screen.findByRole("button", { name: "Plan the import" });
    await judged(second.container);
  });
});
