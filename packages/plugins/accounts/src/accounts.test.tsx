import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import plugin from "./index";
import AccountsPage from "./pages/accounts";
import { connection, providers } from "./test/fixtures";
import { Answer, calls, callsTo, live, problem, routes, signedIn, streamed } from "./test/stub";

const CONNECT = ["accounts:read", "accounts:connect", "accounts:import"];
const TOKEN = "tok-0123456789-not-a-real-token";
// Invented, not a key.
const KEY =
  "-----BEGIN OPENSSH PRIVATE KEY-----\nbm90IGEga2V5\n-----END OPENSSH PRIVATE KEY-----\n";

/** What every input and text area on the page holds: a value is there, not in the markup. */
const held = () =>
  [...document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>("input, textarea")]
    .map((e) => e.value)
    .join("\n");

/** Opens the row menu of `name` from the keyboard, as the kit's tests do. */
async function rowMenu(name: string) {
  const trigger = await screen.findByRole("button", { name: `Actions for ${name}` });
  trigger.focus();
  fireEvent.keyDown(trigger, { key: "Enter" });
  return screen.findByRole("menuitem", { name: "See what it holds" });
}

async function as(permissions: string[]) {
  routes.set("GET /v1/auth/me", signedIn(permissions));
  await refreshSession();
}

function show(url = "/accounts") {
  const history = createMemoryHistory();
  history.set({ value: url });
  const view = render(() => (
    <MemoryRouter history={history}>
      <Route path="/accounts" component={AccountsPage} />
      <Route path="/discovery/:kind/:id" component={() => <p>Found page</p>} />
    </MemoryRouter>
  ));
  return { ...view, history };
}

beforeEach(() => {
  routes.set("GET /v1/accounts/providers", providers);
  routes.set("GET /v1/accounts", { accounts: [connection()], next: null });
  routes.set("GET /v1/discovery/sources", {
    sources: [
      {
        kind: "account.fake",
        id: "acc_c1",
        last_scan: { finished_at: new Date().toISOString(), items: 12 },
      },
    ],
  });
});

afterEach(() => {
  cleanup();
  calls.length = 0;
  for (const key of [...routes.keys()]) if (key !== "GET /v1/auth/me") routes.delete(key);
});

describe("one-time inventory preview", () => {
  const title = "Preview Hetzner Cloud";
  const catalog = { ...providers, previews: [{ id: "hetzner", title: "Hetzner Cloud" }] };
  const path = "/v1/accounts/preview";
  const result = {
    mode: "preview",
    provider: "hetzner",
    items: [
      {
        kind: "cloud.server",
        id: "12",
        name: "<img src=x>",
        facts: {
          status: "running",
          region: "test-1",
          size: "small",
          ipv4: "192.0.2.1",
          vcpus: 2,
          memory_gb: 4,
          disk_gb: 32,
          architecture: "arm",
          extra: TOKEN,
        },
      },
    ],
  };

  async function open() {
    await as(CONNECT);
    routes.set("GET /v1/accounts/providers", catalog);
    show();
    fireEvent.click(await screen.findByRole("button", { name: title }));
    const dialog = within(await screen.findByRole("dialog"));
    const token = dialog.getByLabelText("Read-only project token") as HTMLInputElement;
    const submit = dialog.getByRole("button", { name: "Preview servers" });
    return { dialog, token, submit };
  }

  it("requires both a preview-capable provider and permission to connect", async () => {
    await as(CONNECT);
    const { unmount } = show();
    await screen.findAllByText("Fake provider");
    expect(screen.queryByRole("button", { name: title })).toBeNull();
    unmount();
    routes.set("GET /v1/accounts/providers", catalog);
    await as(["accounts:read"]);
    show();
    await screen.findAllByText("Fake provider");
    expect(screen.queryByRole("button", { name: title })).toBeNull();
  });

  it("sends a token only on request, renders allowed facts as text and discards results on close", async () => {
    routes.set(`POST ${path}`, result);
    const { dialog, token, submit } = await open();
    expect(token.type).toBe("password");
    expect(token.autocomplete).toBe("off");
    expect(dialog.getByRole("link", { name: /enrol a server manually/ }).getAttribute("href")).toBe(
      "https://one-docs.ever.co/platform/connected-accounts",
    );
    fireEvent.input(token, { target: { value: "invalid whitespace" } });
    fireEvent.click(submit);
    fireEvent.input(token, { target: { value: TOKEN } });
    expect(callsTo("POST", path)).toHaveLength(0);
    fireEvent.click(submit);
    expect(token.value).toBe("");
    expect(await dialog.findByText("1 server in this project")).toBeTruthy();
    expect(calls.filter((c) => c.method === "POST")).toMatchObject([
      { path, body: { provider: "hetzner", fields: { token: TOKEN } } },
    ]);
    expect(dialog.getByText("<img src=x>")).toBeTruthy();
    expect(dialog.queryByRole("img")).toBeNull();
    expect(dialog.getByText("running · test-1 · small · 192.0.2.1")).toBeTruthy();
    expect(dialog.getByText("2 vCPU · 4 GB RAM · 32 GB disk · arm")).toBeTruthy();
    expect(document.body.innerHTML).not.toContain(TOKEN);
    fireEvent.click(dialog.getByRole("button", { name: "Done" }));
    fireEvent.click(await screen.findByRole("button", { name: title }));
    expect(await screen.findByLabelText("Read-only project token")).toBeTruthy();
    expect(screen.queryByText("1 server in this project")).toBeNull();
    expect(held()).not.toContain(TOKEN);
  });

  it("never echoes a provider error, clears the input and allows a fresh request", async () => {
    routes.set(`POST ${path}`, problem(403, "invalid", TOKEN));
    const { dialog, token, submit } = await open();
    fireEvent.input(token, { target: { value: TOKEN } });
    fireEvent.click(submit);
    expect(await dialog.findByText("Could not read the servers")).toBeTruthy();
    await waitFor(() => expect(document.activeElement).toBe(token));
    expect(held()).not.toContain(TOKEN);
    expect(document.body.innerHTML).not.toContain(TOKEN);
    routes.set(`POST ${path}`, { ...result, items: [] });
    fireEvent.input(token, { target: { value: TOKEN } });
    fireEvent.click(submit);
    expect(await dialog.findByText("No servers in this project.")).toBeTruthy();
    expect(dialog.queryByText("Could not read the servers")).toBeNull();
  });

  it("discards the dialog and any unsubmitted token on a workspace switch", async () => {
    const { token } = await open();
    fireEvent.input(token, { target: { value: TOKEN } });
    const next = signedIn(CONNECT);
    next.workspace.id = "ws_2";
    routes.set("GET /v1/auth/me", next);
    await refreshSession();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(token.value).toBe("");
    expect(callsTo("POST", path)).toHaveLength(0);
  });

  it("ignores late responses after losing permission and prevents duplicate reads", async () => {
    let finish!: (value: unknown) => void;
    routes.set(
      `POST ${path}`,
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    const { token, submit } = await open();
    fireEvent.input(token, { target: { value: TOKEN } });
    fireEvent.click(submit);
    fireEvent.click(submit);
    expect(token.value).toBe("");
    expect(callsTo("POST", path)).toHaveLength(1);
    await as(["accounts:read"]);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    finish(result);
    await as(CONNECT);
    fireEvent.click(await screen.findByRole("button", { name: title }));
    expect(await screen.findByLabelText("Read-only project token")).toBeTruthy();
    expect(screen.queryByText("1 server in this project")).toBeNull();
  });
});

describe("the connected accounts list", () => {
  it("shows each account with its provider, state, last scan and what was found", async () => {
    await as(["accounts:read"]);
    show();
    const link = await screen.findByRole("link", { name: "prod" });
    expect(link.getAttribute("href")).toBe("/discovery/account.fake/acc_c1");
    expect(screen.getAllByText("Fake provider").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Connected").length).toBeGreaterThan(0);
    expect(screen.getAllByText("12").length).toBeGreaterThan(0);
    // A reader connects nothing.
    expect(screen.queryByRole("button", { name: "Connect an account" })).toBeNull();
  });

  it("offers a file's import to who may import, and connecting only to who may connect", async () => {
    await as(["accounts:read", "accounts:import"]);
    show();
    const link = await screen.findByRole("link", { name: "Import a file" });
    expect(link.getAttribute("href")).toBe("/accounts/imports/new");
    expect(screen.queryByRole("button", { name: "Connect an account" })).toBeNull();
  });

  it("says what connecting does when there is no account yet", async () => {
    await as(CONNECT);
    routes.set("GET /v1/accounts", { accounts: [], next: null });
    show();
    expect(
      await screen.findByText("One lists what it holds and changes nothing there."),
    ).toBeTruthy();
  });

  it("reads again when the accounts topic says something changed", async () => {
    await as(["accounts:read"]);
    show();
    await screen.findByRole("link", { name: "prod" });
    routes.set("GET /v1/accounts", {
      accounts: [connection({ state: "revoked" })],
      next: null,
    });
    await waitFor(() => expect(live("accounts:ws_1")).toBeGreaterThan(0));
    expect((await screen.findAllByText("Refused by the provider")).length).toBeGreaterThan(0);
  });

  it("follows only the topics the member may read: without discovery:read, the accounts one stays live", async () => {
    await as(["accounts:read"]);
    show();
    await screen.findByRole("link", { name: "prod" });
    // The server refuses a whole stream for one topic the member may not follow.
    await waitFor(() => expect(streamed()).toEqual(["accounts:ws_1"]));
    routes.set("GET /v1/accounts", {
      accounts: [connection({ state: "revoked" })],
      next: null,
    });
    await waitFor(() => expect(live("accounts:ws_1")).toBeGreaterThan(0));
    expect((await screen.findAllByText("Refused by the provider")).length).toBeGreaterThan(0);
  });

  it("who may read discovery follows its topic too (the control)", async () => {
    await as(["accounts:read", "discovery:read"]);
    show();
    await screen.findByRole("link", { name: "prod" });
    await waitFor(() => expect(streamed()).toEqual(["accounts:ws_1", "discovery:ws_1"]));
  });

  it("reads again when discovery's topic says a scan changed", async () => {
    await as(["accounts:read", "discovery:read"]);
    show();
    await screen.findByRole("link", { name: "prod" });
    routes.set("GET /v1/discovery/sources", {
      sources: [
        {
          kind: "account.fake",
          id: "acc_c1",
          last_scan: { status: "ok", finished_at: new Date().toISOString(), items: 30 },
        },
      ],
    });
    await waitFor(() => expect(live("discovery:ws_1")).toBeGreaterThan(0));
    expect((await screen.findAllByText("30")).length).toBeGreaterThan(0);
  });

  it("a running scan reads as running, not as nothing found", async () => {
    await as(["accounts:read"]);
    routes.set("GET /v1/discovery/sources", {
      sources: [
        {
          kind: "account.fake",
          id: "acc_c1",
          last_scan: { status: "running", started_at: new Date().toISOString(), items: 0 },
        },
      ],
    });
    show();
    expect((await screen.findAllByText("scanning now")).length).toBeGreaterThan(0);
    expect(screen.queryAllByText("0")).toHaveLength(0);
  });

  it("the last scan's age moves on while the page stays open", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    try {
      await as(["accounts:read"]);
      routes.set("GET /v1/discovery/sources", {
        sources: [
          {
            kind: "account.fake",
            id: "acc_c1",
            last_scan: { status: "ok", finished_at: new Date().toISOString(), items: 12 },
          },
        ],
      });
      show();
      expect((await screen.findAllByText("just now")).length).toBeGreaterThan(0);
      vi.advanceTimersByTime(5 * 60_000);
      expect(screen.getAllByText("5 minutes ago").length).toBeGreaterThan(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("still lists the accounts when discovery cannot be read, its scan and count as dashes", async () => {
    await as(["accounts:read"]);
    routes.set("GET /v1/discovery/sources", problem(403, "forbidden", "discovery:read is needed"));
    const { unmount } = show();
    await screen.findByRole("link", { name: "prod" });
    // Unknown is not "never scanned": both the last scan and what was found read as a dash.
    expect(screen.queryAllByText("never")).toHaveLength(0);
    const dashes = screen.getAllByText("—").length;
    unmount();
    // Control: discovery read, the account not scanned yet: "never", and a dash fewer.
    routes.set("GET /v1/discovery/sources", { sources: [] });
    show();
    expect((await screen.findAllByText("never")).length).toBeGreaterThan(0);
    expect(screen.getAllByText("—").length).toBeLessThan(dashes);
  });

  it("offers a reader no Disconnect", async () => {
    await as(["accounts:read"]);
    show();
    expect(await rowMenu("prod")).toBeTruthy();
    expect(screen.queryByRole("menuitem", { name: "Disconnect" })).toBeNull();
  });

  it("a disconnected account whose credential could not be erased says so, and offers no Disconnect", async () => {
    await as(CONNECT);
    routes.set("GET /v1/accounts", {
      accounts: [connection({ state: "disconnected", credential: { erase_failing: true } })],
      next: null,
    });
    show();
    expect((await screen.findAllByText(/could not be erased/)).length).toBeGreaterThan(0);
    expect(await rowMenu("prod")).toBeTruthy();
    expect(screen.queryByRole("menuitem", { name: "Disconnect" })).toBeNull();
  });

  it("gives a reader no connect dialog, by its address or the command palette", async () => {
    await as(["accounts:read"]);
    show("/accounts?connect=1");
    await screen.findByRole("link", { name: "prod" });
    expect(screen.queryByRole("dialog")).toBeNull();
    const offered = () => (plugin.commands?.() ?? []).map((c) => c.label);
    expect(offered()).not.toContain("Connect an account");
    expect(offered()).toContain("Connected accounts");
    // Control: who may connect is offered it.
    await as(CONNECT);
    expect(offered()).toContain("Connect an account");
  });

  it("offers importing a project file in the palette only to who may import", async () => {
    await as(["accounts:read", "accounts:connect"]);
    const offered = () => (plugin.commands?.() ?? []).map((c) => c.label);
    expect(offered()).not.toContain("Import a project file");
    expect(offered()).toContain("Connected accounts");
    // Control: who may import is offered it.
    await as(["accounts:read", "accounts:import"]);
    expect(offered()).toContain("Import a project file");
  });
});

describe("connecting an account", () => {
  async function openFake() {
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /Fake provider/ }));
    return dialog;
  }

  it("asks for the provider's fields, the secret one password-style, and sends them once", async () => {
    routes.set("POST /v1/accounts", () => new Answer(201, connection()));
    const dialog = await openFake();
    const token = within(dialog).getByLabelText("API token") as HTMLInputElement;
    expect(token.type).toBe("password");
    expect(within(dialog).getByText(/read on every list/)).toBeTruthy();
    expect(within(dialog).getByText("One only reads with this credential.")).toBeTruthy();
    const go = within(dialog).getByRole("button", { name: "Verify and connect" });
    expect((go as HTMLButtonElement).disabled).toBe(true);
    fireEvent.input(token, { target: { value: `  ${TOKEN}\n` } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(go);
    await within(dialog).findByText("What it reads");
    const sent = callsTo("POST", "/v1/accounts");
    expect(sent).toHaveLength(1);
    expect(sent[0]?.body).toEqual({
      provider: "fake",
      method: "token",
      fields: { token: TOKEN, account: "small" },
    });
    // The result: what it reads, and where to see what it holds; the token is nowhere.
    expect(within(dialog).getByText("Servers")).toBeTruthy();
    const see = within(dialog).getByRole("link", { name: "See what it holds" });
    expect(see.getAttribute("href")).toBe("/discovery/account.fake/acc_c1");
    // An input's value is not in the markup: read every control's value.
    expect(held()).not.toContain(TOKEN);
    expect(document.body.innerHTML).not.toContain(TOKEN);
  });

  it("the result names the account at the provider beside its name in One", async () => {
    routes.set("POST /v1/accounts", () => new Answer(201, connection()));
    const dialog = await openFake();
    fireEvent.input(within(dialog).getByLabelText("API token"), { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    expect(await within(dialog).findByText("What it reads")).toBeTruthy();
    expect(screen.getByRole("heading", { name: "Connected prod" })).toBeTruthy();
    // The account the provider verified, by its name there.
    expect(within(dialog).getByText("Acme prod")).toBeTruthy();
    expect(within(dialog).getByText(/The account at Fake provider/)).toBeTruthy();
  });

  it("a refused credential marks a private key that is hidden too, and says to check it", async () => {
    routes.set("POST /v1/accounts", problem(422, "credential_refused", "the provider said 401"));
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /A cloud/ }));
    fireEvent.click(within(dialog).getByRole("tab", { name: "Key pair" }));
    fireEvent.input(within(dialog).getByLabelText("Key id"), { target: { value: "k1" } });
    const area = await within(dialog).findByLabelText("Private key");
    fireEvent.input(area, { target: { value: KEY }, inputType: "insertFromPaste" });
    // Control: before the refusal, the summary says only what is loaded.
    const loaded = await within(dialog).findByRole("group", { name: "Private key" });
    expect(within(loaded).queryByText(/check it/)).toBeNull();
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    expect(await within(dialog).findByText("The provider refused the credential")).toBeTruthy();
    expect(
      (within(dialog).getByLabelText("Key id") as HTMLInputElement).getAttribute("aria-invalid"),
    ).toBe("true");
    const refused = within(dialog).getByRole("group", { name: "Private key" });
    expect(within(refused).getByText(/Show it to check it/)).toBeTruthy();
    expect(refused.querySelector("[data-invalid='true']")).not.toBeNull();
    expect(held()).not.toContain("bm90IGEga2V5");
  });

  it("a refused credential says so, marks the fields, and saves nothing", async () => {
    routes.set("POST /v1/accounts", problem(422, "credential_refused", "the provider said 401"));
    const dialog = await openFake();
    const listed = callsTo("GET", "/v1/accounts").length;
    const token = within(dialog).getByLabelText("API token") as HTMLInputElement;
    fireEvent.input(token, { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    expect(await within(dialog).findByText("The provider refused the credential")).toBeTruthy();
    expect(token.getAttribute("aria-invalid")).toBe("true");
    // Not a retry: the value is what to fix.
    expect(within(dialog).getByRole("button", { name: "Verify and connect" })).toBeTruthy();
    // Nothing was made: no result, the list is not read again, and the value stays to fix.
    expect(within(dialog).queryByText("What it reads")).toBeNull();
    expect(callsTo("GET", "/v1/accounts")).toHaveLength(listed);
    expect(callsTo("POST", "/v1/accounts")).toHaveLength(1);
    expect(token.value).toBe(TOKEN);
  });

  it("a connect in flight is not cancelled: Cancel, Escape and the tabs wait for its answer", async () => {
    let answer: (value: unknown) => void = () => {};
    routes.set("POST /v1/accounts", () => new Promise((resolve) => (answer = resolve)));
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /A cloud/ }));
    // The token's tab panel is named "API token" too: the field is the input.
    const token = () => within(dialog).getByLabelText("API token", { selector: "input" });
    fireEvent.input(token(), { target: { value: TOKEN } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    // What the person sees: the connect is on its way and cannot be stopped.
    expect(await within(dialog).findByText(/cannot be stopped/)).toBeTruthy();
    const cancel = within(dialog).getByRole("button", { name: "Cancel" }) as HTMLButtonElement;
    expect(cancel.disabled).toBe(true);
    fireEvent.click(within(dialog).getByRole("tab", { name: "Key pair" }));
    fireEvent.keyDown(document.activeElement ?? dialog, { key: "Escape" });
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(token()).toBeTruthy();
    answer(new Answer(201, connection()));
    expect(await within(dialog).findByText("What it reads")).toBeTruthy();
    // Control: once answered, Escape closes it.
    fireEvent.keyDown(document.activeElement ?? dialog, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("a connect answered after the dialog was left shows no stale result", async () => {
    let answer: (value: unknown) => void = () => {};
    routes.set("POST /v1/accounts", () => new Promise((resolve) => (answer = resolve)));
    await as(CONNECT);
    const { history } = show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /Fake provider/ }));
    fireEvent.input(within(dialog).getByLabelText("API token"), { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await within(dialog).findByText(/cannot be stopped/);
    // The browser's Back leaves the dialog while it waits.
    history.set({ value: "/accounts" });
    // Closed by its address, Kobalte keeps the dialog in the page, marked closed, until an exit
    // animation ends, which happy-dom never runs.
    await waitFor(() => expect(dialog.hasAttribute("data-closed")).toBe(true));
    const listed = callsTo("GET", "/v1/accounts").length;
    answer(new Answer(201, connection()));
    // The account exists: the list reads again; opened again, the dialog starts afresh.
    await waitFor(() => expect(callsTo("GET", "/v1/accounts").length).toBeGreaterThan(listed));
    fireEvent.click(screen.getByRole("button", { name: "Connect an account" }));
    const again = await screen.findByRole("dialog");
    expect(await within(again).findByRole("button", { name: /Fake provider/ })).toBeTruthy();
    expect(within(again).queryByText("What it reads")).toBeNull();
    expect(held()).not.toContain(TOKEN);
  });

  it("closed by its address (the browser's Back), the dialog keeps nothing typed: opened again it starts afresh", async () => {
    routes.set("POST /v1/accounts", problem(422, "credential_refused", "the provider said 401"));
    await as(CONNECT);
    const { history } = show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /Fake provider/ }));
    fireEvent.input(within(dialog).getByLabelText("API token"), { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await within(dialog).findByText("The provider refused the credential");
    // Control: the value is in the dialog while it is open.
    expect(held()).toContain(TOKEN);
    history.set({ value: "/accounts" });
    await waitFor(() => expect(dialog.hasAttribute("data-closed")).toBe(true));
    expect(held()).not.toContain(TOKEN);
    fireEvent.click(screen.getByRole("button", { name: "Connect an account" }));
    const again = await screen.findByRole("dialog");
    expect(await within(again).findByRole("button", { name: /Fake provider/ })).toBeTruthy();
    expect(within(again).queryByText("The provider refused the credential")).toBeNull();
    expect(held()).not.toContain(TOKEN);
  });

  it("a connect refused after the dialog was left keeps nothing either", async () => {
    let answer: (value: unknown) => void = () => {};
    routes.set("POST /v1/accounts", () => new Promise((resolve) => (answer = resolve)));
    await as(CONNECT);
    const { history } = show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /Fake provider/ }));
    fireEvent.input(within(dialog).getByLabelText("API token"), { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await within(dialog).findByText(/cannot be stopped/);
    history.set({ value: "/accounts" });
    await waitFor(() => expect(dialog.hasAttribute("data-closed")).toBe(true));
    answer(problem(422, "credential_refused", "the provider said 401"));
    await waitFor(() => expect(within(dialog).queryByText(/cannot be stopped/)).toBeNull());
    fireEvent.click(screen.getByRole("button", { name: "Connect an account" }));
    const again = await screen.findByRole("dialog");
    expect(await within(again).findByRole("button", { name: /Fake provider/ })).toBeTruthy();
    expect(within(again).queryByText("The provider refused the credential")).toBeNull();
    expect(held()).not.toContain(TOKEN);
  });

  it("a failed read of the providers says so and tries again", async () => {
    let failing = true;
    routes.set("GET /v1/accounts/providers", () =>
      failing
        ? new Answer(500, { title: "Internal error", status: 500, detail: "the server failed" })
        : providers,
    );
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("The providers could not be read")).toBeTruthy();
    expect(within(dialog).queryByText(/No provider is installed here/)).toBeNull();
    failing = false;
    fireEvent.click(within(dialog).getByRole("button", { name: "Try again" }));
    expect(await within(dialog).findByRole("button", { name: /Fake provider/ })).toBeTruthy();
  });

  it("a private key pasted or read from a file is hidden, its lines counted, shown only when asked", async () => {
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /A cloud/ }));
    fireEvent.click(within(dialog).getByRole("tab", { name: "Key pair" }));
    const area = await within(dialog).findByLabelText("Private key");
    expect(area.tagName).toBe("TEXTAREA");
    fireEvent.input(area, { target: { value: KEY }, inputType: "insertFromPaste" });
    const loaded = await within(dialog).findByRole("group", { name: "Private key" });
    expect(within(loaded).getByText(/3 lines/)).toBeTruthy();
    expect(held()).not.toContain("bm90IGEga2V5");
    expect(document.body.textContent).not.toContain("bm90IGEga2V5");
    const toggle = within(dialog).getByRole("button", { name: "Show the private key" });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(toggle);
    expect((within(dialog).getByLabelText("Private key") as HTMLTextAreaElement).value).toBe(KEY);
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(toggle);
    expect(held()).not.toContain("bm90IGEga2V5");
    // Typed, it shows while it is typed and is hidden once the field is left.
    fireEvent.click(within(dialog).getByRole("button", { name: "Clear the private key" }));
    const typed = await within(dialog).findByLabelText("Private key");
    fireEvent.input(typed, { target: { value: "-----BEGIN" } });
    expect((within(dialog).getByLabelText("Private key") as HTMLTextAreaElement).value).toBe(
      "-----BEGIN",
    );
    fireEvent.blur(typed);
    expect(await within(dialog).findByRole("group", { name: "Private key" })).toBeTruthy();
    expect(held()).not.toContain("-----BEGIN");
  });

  it("a key visible as it is typed reads as shown, and its toggle hides it", async () => {
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /A cloud/ }));
    fireEvent.click(within(dialog).getByRole("tab", { name: "Key pair" }));
    fireEvent.input(await within(dialog).findByLabelText("Private key"), {
      target: { value: "-----BEGIN" },
    });
    const toggle = within(dialog).getByRole("button", { name: "Show the private key" });
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    // A pointer on the toggle keeps the field's focus until the click, so leaving the field does
    // not hide the key first and the click show it again.
    expect(fireEvent.mouseDown(toggle)).toBe(false);
    fireEvent.click(toggle);
    expect(await within(dialog).findByRole("group", { name: "Private key" })).toBeTruthy();
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(held()).not.toContain("-----BEGIN");
    await waitFor(() => expect(document.activeElement).toBe(toggle));
  });

  it("a pointer on Show of a hidden key gives the toggle the focus, as a button's press does", async () => {
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /A cloud/ }));
    fireEvent.click(within(dialog).getByRole("tab", { name: "Key pair" }));
    fireEvent.input(await within(dialog).findByLabelText("Private key"), {
      target: { value: KEY },
      inputType: "insertFromPaste",
    });
    await within(dialog).findByRole("group", { name: "Private key" });
    const toggle = within(dialog).getByRole("button", { name: "Show the private key" });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    // Hidden, no field holds the focus to keep: the press's default (the focus) is left alone.
    expect(fireEvent.mouseDown(toggle)).toBe(true);
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    // Control: shown, the press keeps the text area's focus until the click.
    expect(fireEvent.mouseDown(toggle)).toBe(false);
  });

  it("a refusal whose first field is a hidden key puts the focus on the key's toggle", async () => {
    routes.set("GET /v1/accounts/providers", {
      providers: [
        {
          id: "keyed",
          title: "Keyed cloud",
          family: "cloud",
          source_kind: "account.keyed",
          methods: [
            {
              method: "key",
              fields: [
                {
                  name: "private_key",
                  label: "Private key",
                  secret: true,
                  multiline: true,
                  help: "",
                },
              ],
              scopes: "Read",
            },
          ],
          kinds: ["cloud.server"],
          rate_budget: 100,
        },
      ],
    });
    routes.set("POST /v1/accounts", problem(422, "credential_refused", "the provider said 401"));
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /Keyed cloud/ }));
    fireEvent.input(await within(dialog).findByLabelText("Private key"), {
      target: { value: KEY },
      inputType: "insertFromPaste",
    });
    await within(dialog).findByRole("group", { name: "Private key" });
    // A click puts the focus on the button, as a pointer does (`fireEvent` alone leaves it where
    // the paste put it, on the toggle).
    const submit = within(dialog).getByRole("button", { name: "Verify and connect" });
    submit.focus();
    expect(document.activeElement).toBe(submit);
    fireEvent.click(submit);
    await within(dialog).findByText("The provider refused the credential");
    // The key's field is not in the page while it is hidden: its toggle is what to press to check.
    const toggle = within(dialog).getByRole("button", { name: "Show the private key" });
    await waitFor(() => expect(document.activeElement).toBe(toggle));
  });

  it("announces a connect in flight: its status region is there before its words", async () => {
    routes.set("POST /v1/accounts", () => new Promise(() => {}));
    const dialog = await openFake();
    const region = within(dialog).getByRole("status");
    expect(region.textContent?.trim()).toBe("");
    fireEvent.input(within(dialog).getByLabelText("API token"), { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await waitFor(() => expect(region.textContent).toMatch(/Verifying with Fake provider/));
    expect(within(dialog).getByRole("status")).toBe(region);
  });

  it("a provider that did not answer is retried as it is", async () => {
    let tries = 0;
    routes.set("POST /v1/accounts", () => {
      tries += 1;
      return tries === 1
        ? problem(503, "provider_unavailable", "timed out")
        : new Answer(201, connection());
    });
    const dialog = await openFake();
    fireEvent.input(within(dialog).getByLabelText("API token"), { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    fireEvent.click(await within(dialog).findByRole("button", { name: "Retry" }));
    await within(dialog).findByText("What it reads");
    expect(tries).toBe(2);
  });

  it("keeps the keyboard's place: on the first field, on a refused field, then on the result", async () => {
    let tries = 0;
    routes.set("POST /v1/accounts", () => {
      tries += 1;
      return tries === 1
        ? problem(422, "credential_refused", "the provider said 401")
        : new Answer(201, connection());
    });
    const dialog = await openFake();
    // The provider's button is gone once it is chosen: the focus goes to the first field.
    await waitFor(() =>
      expect(document.activeElement).toBe(within(dialog).getByLabelText("Name in One (optional)")),
    );
    const token = within(dialog).getByLabelText("API token");
    fireEvent.input(token, { target: { value: TOKEN } });
    fireEvent.input(within(dialog).getByLabelText("Account"), { target: { value: "small" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    await within(dialog).findByText("The provider refused the credential");
    // The button was disabled while it waited; the focus goes to the field to fix.
    await waitFor(() => expect(document.activeElement).toBe(token));
    fireEvent.click(within(dialog).getByRole("button", { name: "Verify and connect" }));
    const see = await within(dialog).findByRole("link", { name: "See what it holds" });
    await waitFor(() => expect(document.activeElement).toBe(see));
  });

  it("going back to the providers puts the focus on the first one", async () => {
    const dialog = await openFake();
    fireEvent.click(within(dialog).getByRole("button", { name: "Back" }));
    const first = await within(dialog).findByRole("button", { name: /Fake provider/ });
    await waitFor(() => expect(document.activeElement).toBe(first));
  });

  it("a provider with two methods shows them as tabs, each with its own fields", async () => {
    await as(CONNECT);
    show("/accounts?connect=1");
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(await within(dialog).findByRole("button", { name: /A cloud/ }));
    const pair = within(dialog).getByRole("tab", { name: "Key pair" });
    fireEvent.click(pair);
    await waitFor(() =>
      expect(within(dialog).getByLabelText("Private key").tagName).toBe("TEXTAREA"),
    );
  });
});

describe("disconnecting", () => {
  it("asks for the account's name, then disconnects it and reads the list again", async () => {
    await as(CONNECT);
    routes.set("DELETE /v1/accounts/acc_c1", {
      ...connection({ state: "disconnected" }),
      credential_erased: true,
    });
    show();
    // Kobalte's menu opens from the keyboard and selects on a pointer's release, as the kit tests.
    const trigger = await screen.findByRole("button", { name: "Actions for prod" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "Enter" });
    const item = await screen.findByRole("menuitem", { name: "Disconnect" });
    fireEvent.pointerDown(item, { pointerType: "mouse" });
    fireEvent.pointerUp(item, { pointerType: "mouse" });
    fireEvent.click(item);
    const dialog = await screen.findByRole("dialog");
    const confirm = within(dialog).getByRole("button", { name: "Disconnect" }) as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    fireEvent.input(within(dialog).getByRole("textbox"), { target: { value: "prod" } });
    fireEvent.click(confirm);
    await waitFor(() => expect(callsTo("DELETE", "/v1/accounts/acc_c1")).toHaveLength(1));
    await waitFor(() => expect(callsTo("GET", "/v1/accounts").length).toBeGreaterThan(1));
  });
});
