import "./test/stub";

import type { FoundItemRef } from "@ever-one/plugin-sdk";
import { foundItemActionsFor, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { createSignal, type JSX } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import AccountCard from "./account-card";
import AdoptAction, { POLL_MS } from "./adopt";
import ImportAction from "./import-action";
import plugin from "./index";
import { blocker, connection, importView, planDoc, providers } from "./test/fixtures";
import { Answer, calls, callsTo, live, problem, routes, signedIn } from "./test/stub";

const PLACE = { kind: "account.fake", id: "acc_c1", name: "prod" };
const ALL = ["accounts:read", "accounts:connect", "accounts:import"];
const KEY =
  "-----BEGIN OPENSSH PRIVATE KEY-----\nbm90IGEga2V5\n-----END OPENSSH PRIVATE KEY-----\n";

async function as(permissions: string[]) {
  routes.set("GET /v1/auth/me", signedIn(permissions));
  await refreshSession();
}

function mount(view: () => JSX.Element) {
  const history = createMemoryHistory();
  history.set({ value: "/discovery/account.fake/acc_c1" });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path="/discovery/:kind/:id" component={view} />
      <Route path="/accounts" component={() => <p>The accounts list</p>} />
    </MemoryRouter>
  ));
}

function server(over: Partial<FoundItemRef> = {}): FoundItemRef {
  return {
    id: "dsi_s1",
    kind: "cloud.server",
    key: "cloud.server:4242",
    name: "web-1",
    attrs: { ipv4: "203.0.113.7", private_ipv4: "10.0.0.2" },
    gone_at: null,
    ...over,
  };
}

const project: FoundItemRef = {
  id: "dsi_p1",
  kind: "app.project",
  key: "app.project:web",
  name: "web",
  attrs: {},
  gone_at: null,
};

afterEach(() => {
  cleanup();
  calls.length = 0;
  for (const key of [...routes.keys()]) if (key !== "GET /v1/auth/me") routes.delete(key);
});

describe("the plugin's regions", () => {
  it("claims the head of every account's Found page, servers and projects", () => {
    expect(plugin.foundHeaders?.map((h) => [h.id, h.sourceKinds])).toEqual([
      ["account", ["account.*"]],
    ]);
    expect(plugin.foundItemActions?.map((a) => [a.id, a.kinds, a.permission])).toEqual([
      ["adopt-server", ["cloud.server"], "accounts:read"],
      ["import-project", ["app.project"], "accounts:import"],
    ]);
    expect(foundItemActionsFor([plugin], "cloud.snapshot")).toEqual([]);
  });
});

describe("the account's card", () => {
  it("shows the provider, the account there, its state and what it reads, read-only", async () => {
    await as(ALL);
    routes.set("GET /v1/accounts/providers", providers);
    routes.set(
      "GET /v1/accounts/acc_c1",
      connection({ kinds_readable: ["cloud.server", "cloud.snapshot"] }),
    );
    mount(() => <AccountCard place={PLACE} />);
    expect(await screen.findByText("Acme prod")).toBeTruthy();
    expect(screen.getByText("Connected")).toBeTruthy();
    expect(screen.getByText("Servers")).toBeTruthy();
    expect(screen.getByText("Snapshots")).toBeTruthy();
    expect(screen.getByText(/Read-only: nothing at the provider is changed/)).toBeTruthy();
    await waitFor(() => expect(screen.getByText(/Fake provider/)).toBeTruthy());
  });

  it("verifies on demand and says what the provider answered", async () => {
    await as(ALL);
    routes.set("GET /v1/accounts/acc_c1", connection());
    routes.set("POST /v1/accounts/acc_c1/verify", connection({ state: "revoked" }));
    mount(() => <AccountCard place={PLACE} />);
    const verify = await screen.findByRole("button", { name: "Verify" });
    fireEvent.click(verify);
    await waitFor(() => expect(callsTo("POST", "/v1/accounts/acc_c1/verify")).toHaveLength(1));
    // The button was disabled while it waited; the focus comes back to it.
    await waitFor(() => expect(document.activeElement).toBe(verify));
  });

  it("offers neither Verify nor Disconnect to a reader", async () => {
    await as(["accounts:read"]);
    routes.set("GET /v1/accounts/acc_c1", connection());
    mount(() => <AccountCard place={PLACE} />);
    await screen.findByText("Acme prod");
    expect(screen.queryByRole("button", { name: "Verify" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Disconnect" })).toBeNull();
  });

  it("says what to do when the credential reads less, and shows nothing for another team's place", async () => {
    await as(ALL);
    routes.set(
      "GET /v1/accounts/acc_c1",
      connection({ state: "degraded", kinds_missing: ["app.project"] }),
    );
    const first = mount(() => <AccountCard place={PLACE} />);
    expect(await screen.findByText(/no longer reads Projects/)).toBeTruthy();
    first.unmount();
    routes.set("GET /v1/accounts/acc_c1", problem(404, "not_found", "no such connection"));
    const { container } = mount(() => <AccountCard place={PLACE} />);
    await waitFor(() => expect(callsTo("GET", "/v1/accounts/acc_c1").length).toBeGreaterThan(1));
    expect(container.querySelector("[data-account-card]")).toBeNull();
  });

  it("the last verification's age moves on while the page stays open", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    try {
      await as(ALL);
      routes.set("GET /v1/accounts/acc_c1", connection({ verified_at: new Date().toISOString() }));
      mount(() => <AccountCard place={PLACE} />);
      expect(await screen.findByText(/Last verified just now/)).toBeTruthy();
      vi.advanceTimersByTime(5 * 60_000);
      expect(screen.getByText(/Last verified 5 minutes ago/)).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("disconnects after the name is typed, and goes back to the list", async () => {
    await as(ALL);
    routes.set("GET /v1/accounts/acc_c1", connection());
    routes.set("DELETE /v1/accounts/acc_c1", { credential_erased: true });
    mount(() => <AccountCard place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Disconnect" }));
    const dialog = await screen.findByRole("dialog");
    fireEvent.input(within(dialog).getByRole("textbox"), { target: { value: "prod" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Disconnect" }));
    expect(await screen.findByText("The accounts list")).toBeTruthy();
  });
});

describe("adopting a server", () => {
  it("shows the node an adopted server is, linked, and no Adopt", async () => {
    await as(ALL);
    mount(() => <AdoptAction item={server({ attrs: { one_node: "srv_9" } })} place={PLACE} />);
    const node = await screen.findByRole("link", { name: "Node in One" });
    expect(node.getAttribute("href")).toBe("/infrastructure/servers/srv_9");
    expect(screen.queryByRole("button", { name: /Adopt/ })).toBeNull();
  });

  it("offers Adopt only to who may, and never on a server that is gone", async () => {
    await as(["accounts:read"]);
    const reader = mount(() => <AdoptAction item={server()} place={PLACE} />);
    expect(screen.queryByRole("button", { name: "Adopt web-1" })).toBeNull();
    reader.unmount();
    await as(ALL);
    const gone = mount(() => (
      <AdoptAction item={server({ gone_at: "2026-11-22T09:00:00Z" })} place={PLACE} />
    ));
    expect(screen.queryByRole("button", { name: "Adopt web-1" })).toBeNull();
    gone.unmount();
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    expect(await screen.findByRole("button", { name: "Adopt web-1" })).toBeTruthy();
  });

  it("by a command: shows it once, then follows the adoption live until the agent joins", async () => {
    await as(ALL);
    const waiting = { id: "asl_1", connection: "acc_c1", state: "waiting_link", method: "connect" };
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, {
        adoption: waiting,
        server: "srv_9",
        install: { docker: "docker run … ONE_AGENT_TOKEN=t-once connect", binary: "b", node: "n" },
        repeated: false,
      }),
    );
    routes.set("GET /v1/accounts/adoptions/asl_1", waiting);
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    expect(within(sheet).getByText(/never deletes the server at the provider/)).toBeTruthy();
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    expect(await within(sheet).findByText(/ONE_AGENT_TOKEN=t-once/)).toBeTruthy();
    expect(callsTo("POST", "/v1/accounts/adoptions")[0]?.body).toEqual({
      item: "dsi_s1",
      method: "connect",
    });
    expect(await within(sheet).findByText("Waiting for the agent")).toBeTruthy();
    // A first adopt is not a repeat (the control).
    expect(within(sheet).queryByText(/the same server/)).toBeNull();
    routes.set("GET /v1/accounts/adoptions/asl_1", {
      ...waiting,
      state: "joined",
      server: "srv_9",
    });
    await waitFor(() => expect(live("accounts:ws_1")).toBeGreaterThan(0));
    const open = await within(sheet).findByRole("link", { name: "Open the server" });
    expect(open.getAttribute("href")).toBe("/infrastructure/servers/srv_9");
  });

  it("stays open when the server becomes a node meanwhile, to show the agent joined", async () => {
    await as(ALL);
    const waiting = { id: "asl_7", connection: "acc_c1", state: "waiting_link", method: "connect" };
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, {
        adoption: waiting,
        server: "srv_9",
        install: { docker: "docker run … ONE_AGENT_TOKEN=t-once connect" },
        repeated: false,
      }),
    );
    routes.set("GET /v1/accounts/adoptions/asl_7", waiting);
    const [item, setItem] = createSignal(server());
    mount(() => <AdoptAction item={item()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    expect(await within(sheet).findByText(/ONE_AGENT_TOKEN=t-once/)).toBeTruthy();
    // The agent links: the Found page reads the server again, a node now, before the sheet does.
    routes.set("GET /v1/accounts/adoptions/asl_7", {
      ...waiting,
      state: "joined",
      server: "srv_9",
    });
    setItem(server({ attrs: { ...server().attrs, one_node: "srv_9" } }));
    expect(await screen.findByRole("link", { name: "Node in One", hidden: true })).toBeTruthy();
    expect(sheet.isConnected).toBe(true);
    expect(within(sheet).getByText(/ONE_AGENT_TOKEN=t-once/)).toBeTruthy();
    await waitFor(() => expect(live("accounts:ws_1")).toBeGreaterThan(0));
    expect(await within(sheet).findByRole("link", { name: "Open the server" })).toBeTruthy();
  });

  it("with the live stream down, reads the adoption every 5 s until the agent joins", async () => {
    // Only the interval is faked: the stream stub never opens, so the sheet polls.
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      await as(ALL);
      const waiting = { id: "asl_5", connection: "acc_c1", state: "waiting_link" };
      routes.set(
        "POST /v1/accounts/adoptions",
        new Answer(201, { adoption: waiting, install: { docker: "d" } }),
      );
      routes.set("GET /v1/accounts/adoptions/asl_5", waiting);
      mount(() => <AdoptAction item={server()} place={PLACE} />);
      fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
      const sheet = await screen.findByRole("dialog");
      fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
      expect(await within(sheet).findByText("Waiting for the agent")).toBeTruthy();
      await waitFor(() => expect(callsTo("GET", "/v1/accounts/adoptions/asl_5")).toHaveLength(1));
      routes.set("GET /v1/accounts/adoptions/asl_5", {
        ...waiting,
        state: "joined",
        server: "srv_9",
      });
      // No event on the topic, and the interval not yet due: nothing reads it again.
      vi.advanceTimersByTime(POLL_MS - 1);
      expect(callsTo("GET", "/v1/accounts/adoptions/asl_5")).toHaveLength(1);
      vi.advanceTimersByTime(1);
      expect(await within(sheet).findByRole("link", { name: "Open the server" })).toBeTruthy();
      expect(callsTo("GET", "/v1/accounts/adoptions/asl_5")).toHaveLength(2);
      // Settled: the poll stops.
      vi.advanceTimersByTime(POLL_MS * 3);
      expect(callsTo("GET", "/v1/accounts/adoptions/asl_5")).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("over SSH: the host comes from the provider, the key is sent once and kept nowhere", async () => {
    await as(ALL);
    const booting = {
      id: "asl_2",
      state: "bootstrapping",
      method: "ssh",
      program: "prg_7",
    };
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, {
        adoption: booting,
        install: {},
        warning: "the first host key was trusted",
      }),
    );
    routes.set("GET /v1/accounts/adoptions/asl_2", booting);
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("tab", { name: "Over SSH" }));
    const host = (await within(sheet).findByLabelText("Host")) as HTMLInputElement;
    expect(host.value).toBe("203.0.113.7");
    const go = within(sheet).getByRole("button", { name: "Adopt over SSH" }) as HTMLButtonElement;
    expect(go.disabled).toBe(true);
    fireEvent.input(within(sheet).getByLabelText("Private key"), { target: { value: KEY } });
    fireEvent.click(go);
    const link = await within(sheet).findByRole("link", { name: "Follow the installation" });
    expect(link.getAttribute("href")).toBe("/operations/prg_7");
    expect(within(sheet).getByText("the first host key was trusted")).toBeTruthy();
    expect(callsTo("POST", "/v1/accounts/adoptions")[0]?.body).toEqual({
      item: "dsi_s1",
      method: "ssh",
      ssh: { host: "203.0.113.7", user: "root", port: 22, private_key: KEY },
    });
    expect(document.body.innerHTML).not.toContain("bm90IGEga2V5");
    // An input's value is not in the markup: read every control's value too.
    const values = [...document.querySelectorAll("textarea, input")].map(
      (e) => (e as HTMLInputElement).value,
    );
    expect(values.join("\n")).not.toContain("bm90IGEga2V5");
    // No command to copy: the focus goes to the installation's link.
    await waitFor(() => expect(document.activeElement).toBe(link));
  });

  it("over SSH: a pasted private key is hidden, its lines counted, shown only when asked", async () => {
    await as(ALL);
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("tab", { name: "Over SSH" }));
    const area = await within(sheet).findByLabelText("Private key");
    fireEvent.input(area, { target: { value: KEY }, inputType: "insertFromPaste" });
    const loaded = await within(sheet).findByRole("group", { name: "Private key" });
    expect(within(loaded).getByText(/3 lines/)).toBeTruthy();
    expect(sheet.textContent).not.toContain("bm90IGEga2V5");
    expect([...sheet.querySelectorAll("textarea")].map((t) => t.value).join("\n")).not.toContain(
      "bm90IGEga2V5",
    );
    fireEvent.click(within(sheet).getByRole("button", { name: "Show the private key" }));
    expect((within(sheet).getByLabelText("Private key") as HTMLTextAreaElement).value).toBe(KEY);
  });

  it("keeps the keyboard's place: on its button after a refusal, on the first command after", async () => {
    await as(ALL);
    routes.set(
      "POST /v1/accounts/adoptions",
      problem(402, "plan_required", "BYO servers need the Pro plan (this team is on Hobby)"),
    );
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    const go = within(sheet).getByRole("button", { name: "Adopt and show the command" });
    fireEvent.click(go);
    expect(await within(sheet).findByText(/BYO servers need the Pro plan/)).toBeTruthy();
    // The button was disabled while it waited; the focus comes back to it.
    await waitFor(() => expect(document.activeElement).toBe(go));
    const waiting = { id: "asl_4", state: "waiting_link", method: "connect" };
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, { adoption: waiting, install: { docker: "d", node: "n" } }),
    );
    routes.set("GET /v1/accounts/adoptions/asl_4", waiting);
    fireEvent.click(go);
    await within(sheet).findByText("Waiting for the agent");
    const [first] = within(sheet).getAllByRole("button", { name: /^Copy / });
    await waitFor(() => expect(document.activeElement).toBe(first));
  });

  it("stops at an agent that linked from another machine", async () => {
    await as(ALL);
    const mismatch = { id: "asl_3", state: "mismatch", method: "connect" };
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, { adoption: mismatch, install: { docker: "d" } }),
    );
    routes.set("GET /v1/accounts/adoptions/asl_3", mismatch);
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    expect(await within(sheet).findByText("Linked from another machine")).toBeTruthy();
    expect(within(sheet).getByText(/linked from another machine than this one/)).toBeTruthy();
  });

  it("an adopt on its way keeps the sheet open: Cancel, Escape and its close button wait for the answer", async () => {
    await as(ALL);
    let answer: (value: unknown) => void = () => {};
    routes.set("POST /v1/accounts/adoptions", () => new Promise((resolve) => (answer = resolve)));
    const waiting = { id: "asl_6", state: "waiting_link", method: "connect" };
    routes.set("GET /v1/accounts/adoptions/asl_6", waiting);
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    await waitFor(() => expect(callsTo("POST", "/v1/accounts/adoptions")).toHaveLength(1));
    const cancel = within(sheet).getByRole("button", { name: "Cancel" }) as HTMLButtonElement;
    expect(cancel.disabled).toBe(true);
    fireEvent.keyDown(document.activeElement ?? sheet, { key: "Escape" });
    fireEvent.click(within(sheet).getByRole("button", { name: "Close" }));
    expect(screen.getByRole("dialog")).toBe(sheet);
    // The commands are shown once: the sheet is still there to show them.
    answer(new Answer(201, { adoption: waiting, install: { docker: "docker run … t-once" } }));
    expect(await within(sheet).findByText(/t-once/)).toBeTruthy();
    // Control: once answered, Escape closes it.
    fireEvent.keyDown(document.activeElement ?? sheet, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("says when an adopt asked again answers the same server, and why no command comes", async () => {
    await as(ALL);
    const waiting = { id: "asl_7", state: "waiting_link", method: "connect" };
    routes.set("GET /v1/accounts/adoptions/asl_7", waiting);
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, {
        adoption: waiting,
        install: { docker: "docker run … t-again" },
        repeated: true,
      }),
    );
    const first = mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    expect(await within(sheet).findByText(/t-again/)).toBeTruthy();
    expect(within(sheet).getByText(/the same server/)).toBeTruthy();
    first.unmount();
    // Its agent linked before: no new token, and the answer says what to do instead.
    routes.set(
      "POST /v1/accounts/adoptions",
      new Answer(201, {
        adoption: waiting,
        install: null,
        repeated: true,
        next: "this server's agent has linked before with its own token, which still works: Start the agent again on the machine",
      }),
    );
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const again = await screen.findByRole("dialog");
    fireEvent.click(within(again).getByRole("button", { name: "Adopt and show the command" }));
    expect(await within(again).findByText(/Start the agent again on the machine/)).toBeTruthy();
    expect(within(again).getByText(/the same server/)).toBeTruthy();
    expect(within(again).queryByRole("button", { name: /^Copy / })).toBeNull();
  });

  it("says when the machine is adopted already", async () => {
    await as(ALL);
    routes.set(
      "POST /v1/accounts/adoptions",
      problem(409, "already_adopted", "adoption asl_1 waits for its agent"),
    );
    mount(() => <AdoptAction item={server()} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Adopt web-1" }));
    const sheet = await screen.findByRole("dialog");
    fireEvent.click(within(sheet).getByRole("button", { name: "Adopt and show the command" }));
    expect(await within(sheet).findByText(/This machine is adopted already/)).toBeTruthy();
  });
});

describe("importing a project", () => {
  function plan(over: Record<string, unknown> = {}) {
    return new Answer(201, { ...planDoc(over), import: "aim_1", state: "planned" });
  }

  async function openSheet() {
    mount(() => <ImportAction item={project} place={PLACE} />);
    fireEvent.click(await screen.findByRole("button", { name: "Import web" }));
    return screen.findByRole("dialog");
  }

  it("plans it, shows the plan, and waits for each variable without a value", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan());
    const sheet = await openSheet();
    expect(await within(sheet).findByText("What One will create")).toBeTruthy();
    expect(callsTo("POST", "/v1/accounts/imports")[0]?.body).toEqual({ item: "dsi_p1" });
    expect(within(sheet).getByText("www.example.com")).toBeTruthy();
    expect(within(sheet).getByText("cron")).toBeTruthy();
    const go = within(sheet).getByRole("button", {
      name: "Import and deploy",
    }) as HTMLButtonElement;
    expect(go.disabled).toBe(true);
    expect(within(sheet).getByText("Give a value for DATABASE_URL.")).toBeTruthy();
    const value = within(sheet).getByLabelText(/^DATABASE_URL/) as HTMLInputElement;
    expect(value.type).toBe("password");
    fireEvent.input(value, { target: { value: "postgres://u:pw@h/db" } });
    expect(go.disabled).toBe(false);
    const link = within(sheet).getByRole("link", { name: "Open the import's page" });
    expect(link.getAttribute("href")).toBe("/accounts/imports/aim_1");
  });

  it("a blocker keeps the button disabled and says why", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan({ findings: [blocker], blocked: true }));
    const sheet = await openSheet();
    const go = (await within(sheet).findByRole("button", {
      name: "Import and deploy",
    })) as HTMLButtonElement;
    expect(go.disabled).toBe(true);
    expect(within(sheet).getByText(/A blocker is listed/)).toBeTruthy();
    expect(within(sheet).getByText(/set the build command/)).toBeTruthy();
  });

  it("names what blocks the deploy plan, with its fix and where to make it", async () => {
    await as(ALL);
    routes.set(
      "POST /v1/accounts/imports",
      plan({
        deploy_plan: {
          operations: [{ op: "create_project", subject: "web" }],
          blocked: true,
          findings: [
            {
              code: "source.private",
              level: "blocker",
              subject: "github.com:acme/private",
              fix: "Not found, or private: connect the Git host that holds it, then detect again.",
              next: "connect_git",
              check: "source.access",
            },
            {
              code: "check_unavailable",
              level: "warning",
              subject: "registry",
              fix: "The registry check did not answer.",
              check: "registry",
            },
            // Control: what the deploy plan only notes stays out (its operations say it).
            {
              code: "environment.created",
              level: "info",
              subject: "staging-notes",
              fix: "The environment is created.",
              check: "names",
            },
          ],
        },
        blocked: true,
      }),
    );
    const sheet = await openSheet();
    const blockers = await within(sheet).findByRole("region", { name: "Blockers" });
    expect(within(blockers).getByText("github.com:acme/private")).toBeTruthy();
    expect(within(blockers).getByText(/connect the Git host that holds it/)).toBeTruthy();
    const where = within(blockers).getByRole("link", { name: "Connect a Git host" });
    expect(where.getAttribute("href")).toBe("/settings/git");
    const warnings = within(sheet).getByRole("region", { name: "Warnings" });
    expect(within(warnings).getByText(/The registry check did not answer/)).toBeTruthy();
    expect(within(sheet).queryByText("staging-notes")).toBeNull();
    // The button says why it waits, with the blocker counted, never only "blocked".
    expect(within(sheet).getByText(/^A blocker is listed/)).toBeTruthy();
    expect(within(sheet).queryByText("The deploy plan is blocked.")).toBeNull();
    const go = within(sheet).getByRole("button", {
      name: "Import and deploy",
    }) as HTMLButtonElement;
    expect(go.disabled).toBe(true);
  });

  it("shows the source's commands the plan holds, under the deploy flow's names", async () => {
    await as(ALL);
    routes.set(
      "POST /v1/accounts/imports",
      plan({
        flow_input: {
          project: "web",
          repository: "github.com:acme/web",
          ref: "main",
          root: "apps/web",
          build: { install: "npm ci", build: "npm run build", start: "npm start" },
        },
      }),
    );
    const sheet = await openSheet();
    const source = await within(sheet).findByRole("region", { name: "The source" });
    const facts = [...source.querySelectorAll("dt")].map((dt) => [
      dt.textContent,
      dt.nextElementSibling?.textContent,
    ]);
    expect(facts).toEqual([
      ["Project", "web"],
      ["Repository", "github.com:acme/web"],
      ["Branch", "main"],
      ["Root", "apps/web"],
      ["Install", "npm ci"],
      ["Build", "npm run build"],
      ["Start", "npm start"],
    ]);
  });

  it("a double click sends one apply, under one key, and links the deployment", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan());
    let release: (v: unknown) => void = () => {};
    routes.set("POST /v1/accounts/imports/aim_1/apply", () =>
      new Promise((resolve) => {
        release = resolve;
      }).then(() => new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" })),
    );
    const sheet = await openSheet();
    fireEvent.input(await within(sheet).findByLabelText(/^DATABASE_URL/), {
      target: { value: "postgres://x" },
    });
    const go = within(sheet).getByRole("button", { name: "Import and deploy" });
    fireEvent.click(go);
    fireEvent.click(go);
    await waitFor(() =>
      expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")).toHaveLength(1),
    );
    release(null);
    const follow = await within(sheet).findByRole("link", { name: "Follow the deployment" });
    expect(follow.getAttribute("href")).toBe("/deploy/flows/dfl_1");
    const [apply] = callsTo("POST", "/v1/accounts/imports/aim_1/apply");
    expect(apply?.body).toEqual({
      plan_hash: "h1",
      values: { DATABASE_URL: "postgres://x" },
      copy_values: false,
    });
    expect(apply?.headers["idempotency-key"]).toBeTruthy();
  });

  it("a resend after a lost answer uses the same key; a changed plan is read again", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan());
    let tries = 0;
    routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
      tries += 1;
      if (tries === 1) return problem(503, "provider_unavailable", "try again");
      if (tries === 2) return problem(409, "plan_changed", "the source changed");
      return new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_2" });
    });
    const changed = planDoc({
      plan_hash: "h2",
      unmapped: [{ feature: "queues", detail: "a new queue at the source" }],
    });
    routes.set("GET /v1/accounts/imports/aim_1", importView({ plan_hash: "h2", plan: changed }));
    const sheet = await openSheet();
    fireEvent.input(await within(sheet).findByLabelText(/^DATABASE_URL/), {
      target: { value: "postgres://x" },
    });
    const go = within(sheet).getByRole("button", { name: "Import and deploy" });
    fireEvent.click(go);
    await within(sheet).findByText("try again", { exact: false });
    fireEvent.click(go);
    // The new plan is shown; the typed value stays; the new plan is sent under a new key.
    expect(await within(sheet).findByText("queues")).toBeTruthy();
    expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1);
    expect((within(sheet).getByLabelText(/^DATABASE_URL/) as HTMLInputElement).value).toBe(
      "postgres://x",
    );
    expect(
      (within(sheet).getByRole("button", { name: "Import and deploy" }) as HTMLButtonElement)
        .disabled,
    ).toBe(false);
    fireEvent.click(within(sheet).getByRole("button", { name: "Import and deploy" }));
    await within(sheet).findByRole("link", { name: "Follow the deployment" });
    const sent = callsTo("POST", "/v1/accounts/imports/aim_1/apply");
    expect(sent.map((c) => (c.body as { plan_hash: string }).plan_hash)).toEqual([
      "h1",
      "h1",
      "h2",
    ]);
    const keys = sent.map((c) => c.headers["idempotency-key"]);
    expect(keys[0]).toBe(keys[1]);
    expect(keys[2]).not.toBe(keys[1]);
  });

  it("copying the values sends none typed and leaves nothing to generate, as the fields say", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan({ values_copyable: true }));
    routes.set(
      "POST /v1/accounts/imports/aim_1/apply",
      new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" }),
    );
    const sheet = await openSheet();
    const value = (await within(sheet).findByLabelText(/^DATABASE_URL/)) as HTMLInputElement;
    // A value typed before the copy is switched on.
    fireEvent.input(value, { target: { value: "typed-before" } });
    fireEvent.click(
      within(sheet).getByRole("switch", { name: "Copy the values from the platform" }),
    );
    expect(within(sheet).getAllByText("Copied from the platform")).toHaveLength(2);
    expect(value.disabled).toBe(true);
    expect(value.value).toBe("");
    for (const generate of within(sheet).getAllByRole("button", { name: /^Generate/ })) {
      expect((generate as HTMLButtonElement).disabled).toBe(true);
    }
    fireEvent.click(within(sheet).getByRole("button", { name: "Import and deploy" }));
    await within(sheet).findByRole("link", { name: "Follow the deployment" });
    expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")[0]?.body).toEqual({
      plan_hash: "h1",
      values: {},
      copy_values: true,
    });
    expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")[0]?.raw).not.toContain(
      "typed-before",
    );
  });

  it("copying switched off again gives the typed values back, and sends them (control)", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan({ values_copyable: true }));
    routes.set(
      "POST /v1/accounts/imports/aim_1/apply",
      new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" }),
    );
    const sheet = await openSheet();
    const value = (await within(sheet).findByLabelText(/^DATABASE_URL/)) as HTMLInputElement;
    fireEvent.input(value, { target: { value: "typed-before" } });
    const copy = within(sheet).getByRole("switch", { name: "Copy the values from the platform" });
    fireEvent.click(copy);
    fireEvent.click(copy);
    expect(value.disabled).toBe(false);
    expect(value.value).toBe("typed-before");
    const [generate] = within(sheet).getAllByRole("button", { name: /^Generate/ });
    expect((generate as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(within(sheet).getByRole("button", { name: "Import and deploy" }));
    await within(sheet).findByRole("link", { name: "Follow the deployment" });
    expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")[0]?.body).toEqual({
      plan_hash: "h1",
      values: { DATABASE_URL: "typed-before" },
      copy_values: false,
    });
  });

  it("forgets the typed values once the apply is taken, and keeps them after a refusal", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan());
    let tries = 0;
    routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
      tries += 1;
      return tries === 1
        ? problem(503, "provider_unavailable", "try again")
        : new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" });
    });
    const sheet = await openSheet();
    const value = (await within(sheet).findByLabelText(/^DATABASE_URL/)) as HTMLInputElement;
    fireEvent.input(value, { target: { value: "postgres://x" } });
    const go = within(sheet).getByRole("button", { name: "Import and deploy" });
    fireEvent.click(go);
    await within(sheet).findByText("try again", { exact: false });
    // Refused: the value stays, to send again.
    expect(value.value).toBe("postgres://x");
    fireEvent.click(go);
    await within(sheet).findByRole("link", { name: "Follow the deployment" });
    // Taken: the sheet stays open on the import's state, and keeps no value.
    expect((within(sheet).getByLabelText(/^DATABASE_URL/) as HTMLInputElement).value).toBe("");
    expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")).toHaveLength(2);
  });

  it("an apply on its way keeps the sheet open: Escape and both Close buttons wait for the answer", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan({ variables: [] }));
    let answer: (value: unknown) => void = () => {};
    routes.set(
      "POST /v1/accounts/imports/aim_1/apply",
      () => new Promise((resolve) => (answer = resolve)),
    );
    const sheet = await openSheet();
    fireEvent.click(await within(sheet).findByRole("button", { name: "Import and deploy" }));
    await waitFor(() =>
      expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")).toHaveLength(1),
    );
    const closes = within(sheet).getAllByRole("button", { name: "Close" });
    expect(closes).toHaveLength(2);
    fireEvent.keyDown(document.activeElement ?? sheet, { key: "Escape" });
    for (const close of closes) fireEvent.click(close);
    expect(screen.getByRole("dialog")).toBe(sheet);
    // The answer links the deployment: the sheet is still there to show it.
    answer(new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" }));
    expect(await within(sheet).findByRole("link", { name: "Follow the deployment" })).toBeTruthy();
    // Control: once answered, Escape closes it.
    fireEvent.keyDown(document.activeElement ?? sheet, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("says what the plan's sections promise, as spec 081 §7.3 does", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan({ values_copyable: true }));
    const sheet = await openSheet();
    const variables = await within(sheet).findByRole("region", { name: "Variables" });
    expect(
      within(variables).getByText(
        /the values go straight to the team's secrets and are never shown/,
      ),
    ).toBeTruthy();
    const domains = within(sheet).getByRole("region", { name: "Domains to move" });
    expect(within(domains).getByText(/One never moves a domain by itself/)).toBeTruthy();
    const none = within(sheet).getByRole("region", { name: "No equivalent here" });
    expect(within(none).getByText("cron")).toBeTruthy();
    const docs = within(none).getByRole("link", { name: /what has no equivalent/ });
    expect(docs.getAttribute("href")).toBe(
      "https://one-docs.ever.co/platform/connected-accounts#importers",
    );
  });

  it("an apply refused as the import is taken reads it again: its state, its deployment, no value", async () => {
    await as(ALL);
    routes.set("POST /v1/accounts/imports", plan());
    routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: "dfl_9" }));
    routes.set(
      "POST /v1/accounts/imports/aim_1/apply",
      problem(409, "import_state", "the import is applying"),
    );
    const sheet = await openSheet();
    fireEvent.input(await within(sheet).findByLabelText(/^DATABASE_URL/), {
      target: { value: "postgres://x" },
    });
    fireEvent.click(within(sheet).getByRole("button", { name: "Import and deploy" }));
    expect(await within(sheet).findByText(/the import is applying/)).toBeTruthy();
    await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
    const follow = await within(sheet).findByRole("link", { name: "Follow the deployment" });
    expect(follow.getAttribute("href")).toBe("/deploy/flows/dfl_9");
    expect(within(sheet).queryByText(/Whoever applied it finishes it/)).toBeNull();
    expect((within(sheet).getByLabelText(/^DATABASE_URL/) as HTMLInputElement).value).toBe("");
  });
});
