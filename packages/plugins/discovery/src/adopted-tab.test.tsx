import "./test/stub";

import type { ResourceRef } from "@ever-one/plugin-sdk";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import AdoptedTab from "./adopted-tab";
import type { Adoption, Item } from "./model";
import { NO_STRING, RLO } from "./test/hostile";
import fixture from "./test/small-server.json";
import { Answer, calls, live, problem, routes, signedIn } from "./test/stub";

const READ = ["discovery:read"];
const OPERATE = ["discovery:read", "discovery:operate"];

const stack = (fixture.items as Item[]).find((i) => i.key === "stack:shop") as Item;

const adoption: Adoption = {
  id: "adp_1",
  item: stack.id,
  source_kind: "fixture",
  source_id: "demo-server",
  key: "stack:shop",
  resource: "res_1",
  name: "shop",
  project: "imported",
  environment: "production",
  verbs: ["status", "logs", "start", "stop", "restart", "exec"],
  effect: "none",
  includes: ["container:shop-app-1"],
  adopted_by: "acc_1",
  adopted_at: "2026-11-13T11:05:00Z",
  active: true,
  released_at: null,
  released_by: null,
};

const resource: ResourceRef = {
  id: "res_1",
  kind: "adopted",
  name: "shop",
  spec: { source_kind: "fixture", source_id: "demo-server", item_key: "stack:shop" },
  labels: {},
  status: { phase: "" },
} as unknown as ResourceRef;

const ADOPTION_PATH = "GET /v1/discovery/adoptions?resource=res_1&limit=1";
const RELEASED_PATH = "GET /v1/discovery/adoptions?resource=res_1&active=false&limit=1";
const INSPECT = "POST /v1/discovery/adoptions/adp_1/inspect";
const ACTIONS = "POST /v1/discovery/adoptions/adp_1/actions";
/** The workspace's live topic: an event on it makes the page read the adoption again. */
const TOPIC = "discovery:ws_1";
const act = () => calls.filter((c) => c.method === "POST" && c.path.endsWith("/actions"));
const inspect = () => calls.filter((c) => c.method === "POST" && c.path.endsWith("/inspect"));

async function as(permissions: string[]) {
  routes.set("GET /v1/auth/me", signedIn(permissions));
  await refreshSession();
}

function show() {
  const history = createMemoryHistory();
  history.set({ value: "/r/res_1" });
  return render(() => (
    <MemoryRouter history={history}>
      <Route
        path="/r/:id"
        component={() => <AdoptedTab resource={resource} project="imported" refetch={() => {}} />}
      />
    </MemoryRouter>
  ));
}

const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;

beforeEach(() => {
  routes.set(ADOPTION_PATH, { adoptions: [adoption], next: null });
  routes.set(`GET /v1/discovery/items/${stack.id}`, {
    ...stack,
    history: [
      { kind: "found", changed: [], first_scan: true, scan: null, at: "2026-11-13T10:00:00Z" },
    ],
    adoptions: [adoption],
  });
  routes.set("GET /v1/discovery/sources", {
    sources: [fixture.place],
    source_kinds: [{ kind: "fixture", title: "Fixtures" }],
    unavailable: [],
    kinds: fixture.kinds,
  });
  routes.set("GET /v1/discovery/items", { items: fixture.items, next: null });
});

afterEach(() => {
  cleanup();
  calls.length = 0;
  for (const key of [...routes.keys()]) if (key.startsWith("POST ")) routes.delete(key);
});

describe("an adopted thing's page", () => {
  it("shows where it runs, what was found about it, and its verbs as buttons", async () => {
    await as(OPERATE);
    routes.set(`GET /v1/discovery/items/${stack.id}`, {
      ...stack,
      history: [
        { kind: "noted", changed: ["restart.none"], first_scan: false, scan: null, at: null },
        { kind: "found", changed: [], first_scan: true, scan: null, at: "2026-11-13T10:00:00Z" },
      ],
      adoptions: [adoption],
    });
    show();
    expect(await screen.findByText("Adopted in place")).toBeTruthy();
    expect(screen.getByRole("link", { name: "Demo server" }).getAttribute("href")).toBe(
      "/discovery/fixture/demo-server",
    );
    const verbs = screen.getByRole("group", { name: "What to ask it" });
    expect(
      within(verbs)
        .getAllByRole("button")
        .map((b) => b.textContent),
    ).toEqual(["Status", "Logs", "Start", "Stop", "Restart"]);
    expect(screen.getByText(/Not offered on this page yet: run a command/)).toBeTruthy();
    // What the scan found: its links (the containers part of it) and its history.
    await waitFor(() =>
      expect(screen.getByRole("list", { name: "Connected things" }).textContent).toContain(
        "shop-app-1",
      ),
    );
    expect(screen.getByText("Found like this at the first look")).toBeTruthy();
    expect(screen.getByText("Noted: Won't restart"), "a noted entry names its note").toBeTruthy();
    expect(screen.getByText(/^Adopted as/).textContent).toBe("Adopted as shop");
  });

  it("asks before a change, and sends it named by an Idempotency-Key", async () => {
    await as(OPERATE);
    routes.set("POST /v1/discovery/adoptions/adp_1/actions", {
      state: "running",
      since: "2026-11-13T12:00:00Z",
    });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByRole("heading", { name: "Restart shop?" })).toBeTruthy();
    expect(act()).toHaveLength(0);
    fireEvent.click(within(dialog).getByRole("button", { name: "Restart" }));
    await waitFor(() => expect(act()).toHaveLength(1));
    expect(act()[0]?.body).toEqual({ verb: "restart" });
    const key = act()[0]?.headers["idempotency-key"] ?? "";
    expect(key).toMatch(/^console-[0-9a-f-]{36}$/);
    await screen.findByText(/^Restart:/);
    expect(document.querySelector('[data-answer="restart"]')?.textContent).toContain("running");
    // Another press is another act, with a name of its own.
    fireEvent.click(button("Restart"));
    fireEvent.click(
      within(await screen.findByRole("dialog")).getByRole("button", { name: "Restart" }),
    );
    await waitFor(() => expect(act()).toHaveLength(2));
    expect(act()[1]?.headers["idempotency-key"]).not.toBe(key);
  });

  it("reads status and logs at once, and shows log lines as text only", async () => {
    await as(READ);
    routes.set("POST /v1/discovery/adoptions/adp_1/inspect", (call: { body: unknown }) =>
      (call.body as { verb: string }).verb === "logs"
        ? { lines: ["web 1 ready", `evil${RLO}gnp`, NO_STRING, { nested: ["x"] }] }
        : { state: "running", detail: "3 of 3 containers run" },
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Status" }));
    await screen.findByText("3 of 3 containers run");
    expect(inspect()[0]?.body).toEqual({ verb: "status" });
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(button("Logs"));
    const pre = await waitFor(() => {
      const found = document.querySelector('[data-answer="logs"] pre');
      if (!found) throw new Error("no log yet");
      return found;
    });
    expect(inspect()[1]?.body).toEqual({ verb: "logs", args: { lines: 200 } });
    expect(pre.textContent).toContain("web 1 ready");
    expect(pre.textContent).toContain("evilgnp");
    expect(pre.textContent).not.toContain(RLO);
    expect(pre.textContent).toContain('{"toString":0}');
    expect(pre.textContent).not.toContain("[native code]");
  });

  it("disables the changes without discovery:operate, and says why (control: reads stay)", async () => {
    await as(READ);
    show();
    await screen.findByRole("button", { name: "Status" });
    for (const verb of ["Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(true);
      expect(button(verb).title).toContain("discovery:operate");
    }
    expect(button("Status").disabled).toBe(false);
    expect(button("Logs").disabled).toBe(false);
    expect(document.querySelector("[data-disabled-reasons]")?.textContent).toContain(
      "need the discovery:operate permission",
    );
  });

  it("disables the changes with the server's own sentence when its owner did not allow them", async () => {
    await as(OPERATE);
    const sentence =
      "this server does not let Ever One change adopted things: set ONE_AGENT_ADOPTED=control in the agent's environment and restart the agent.";
    routes.set("POST /v1/discovery/adoptions/adp_1/actions", () =>
      problem(501, "source_unsupported", sentence),
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Stop" }));
    fireEvent.click(
      within(await screen.findByRole("dialog")).getByRole("button", { name: "Stop" }),
    );
    await screen.findByText("Changes are off on this server");
    expect(screen.getAllByText(/ONE_AGENT_ADOPTED=control/).length).toBeGreaterThan(0);
    for (const verb of ["Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(true);
      expect(button(verb).title).toContain("ONE_AGENT_ADOPTED=control");
    }
    expect(button("Status").disabled).toBe(false);
  });

  it("disables every verb when reading is off too", async () => {
    await as(OPERATE);
    routes.set("POST /v1/discovery/adoptions/adp_1/inspect", () =>
      problem(
        501,
        "source_unsupported",
        "this server does not let Ever One read adopted things: set ONE_AGENT_ADOPTED=read or control.",
      ),
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Status" }));
    await screen.findByText("Reading is off on this server");
    for (const verb of ["Status", "Logs", "Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(true);
    }
  });

  it("explains a change sent and not confirmed: check its status first", async () => {
    await as(OPERATE);
    routes.set("POST /v1/discovery/adoptions/adp_1/actions", () =>
      problem(504, "act_unconfirmed", "no answer in time; check its status before trying again"),
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
    fireEvent.click(
      within(await screen.findByRole("dialog")).getByRole("button", { name: "Restart" }),
    );
    await screen.findByText("Not confirmed");
    expect(screen.getByText(/check its status before trying again/)).toBeTruthy();
    // It stays possible to look (and to try again, deliberately).
    expect(button("Status").disabled).toBe(false);
    expect(button("Restart").disabled).toBe(false);
  });

  it("says so when the adoption was released", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, { adoptions: [], next: null });
    routes.set(RELEASED_PATH, {
      adoptions: [{ ...adoption, active: false, released_at: "2026-11-13T12:00:00Z" }],
      next: null,
    });
    show();
    expect(await screen.findByText("Not adopted any more")).toBeTruthy();
    expect(screen.queryByText("Being adopted")).toBeNull();
    expect(screen.queryByRole("button", { name: "Restart" })).toBeNull();
  });

  // An adoption makes its resource before it records itself; until then no adoption, in force or
  // released, names the resource.
  it("says an adoption still being made is being made, not released", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, { adoptions: [], next: null });
    routes.set(RELEASED_PATH, { adoptions: [], next: null });
    show();
    expect(await screen.findByText("Being adopted")).toBeTruthy();
    expect(screen.getByText(/still being recorded/)).toBeTruthy();
    expect(screen.queryByText("Not adopted any more")).toBeNull();
    expect(screen.queryByText(/was released/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Restart" })).toBeNull();
  });

  it("draws an item of hostile shape as text, and keeps its buttons", async () => {
    await as(OPERATE);
    routes.set(`GET /v1/discovery/items/${stack.id}`, {
      ...stack,
      name: `evil${RLO}gnp`,
      attrs: { image: NO_STRING, env: "TOKEN=sentinel-value-1234", ports: [{ host: NO_STRING }] },
      links: [{ rel: NO_STRING, to: 5 }, null, { rel: "part_of", to: "stack:nowhere" }],
      notes: [{ code: "port.public", data: { port: NO_STRING } }, null],
      role: "app",
      history: [{ kind: NO_STRING, changed: null, at: 5 }],
      adoptions: null,
    });
    const { container } = show();
    await screen.findByText("Adopted in place");
    expect(container.textContent).not.toContain("[native code]");
    expect(container.textContent).not.toContain("sentinel-value-1234");
    expect(container.textContent).not.toContain(RLO);
    expect(button("Restart").disabled).toBe(false);
    // Control: the answer the stub gives for an unknown POST is a refusal, said in words.
    routes.set("POST /v1/discovery/adoptions/adp_1/inspect", new Answer(500, {}));
    fireEvent.click(button("Status"));
    await screen.findByText("Not done");
  });
});

describe("what its place says", () => {
  it("offers only what its place carries out now, and says why not the rest", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, {
      adoptions: [
        {
          ...adoption,
          verbs: ["status", "logs"],
          not_offered: [
            { verb: "start", why: "Control of adopted things is off on this server." },
            { verb: "stop", why: "Control of adopted things is off on this server." },
            { verb: "restart", why: "Control of adopted things is off on this server." },
          ],
        },
      ],
      next: null,
    });
    show();
    const verbs = await screen.findByRole("group", { name: "What to ask it" });
    expect(
      within(verbs)
        .getAllByRole("button")
        .map((b) => b.textContent),
    ).toEqual(["Status", "Logs"]);
    const said = document.querySelector("[data-not-offered]")?.textContent ?? "";
    expect(said).toContain("Not offered here now: start, stop, restart.");
    expect(said).toContain("Control of adopted things is off on this server.");
    expect(document.querySelector("[data-place-refused]")).toBeNull();
  });

  // Its reason instead of buttons that would each answer 422, and one reading action that stays, so
  // a refusal recorded while the object was briefly missing can be cleared from here.
  it("says why its place will not act on it, and offers only to check again", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, {
      adoptions: [
        {
          ...adoption,
          place_refused: "a part of the host itself: it is never operated as adopted",
          place_refused_at: "2026-11-15T10:00:00Z",
        },
      ],
      next: null,
    });
    show();
    await waitFor(() => expect(document.querySelector("[data-place-refused]")).toBeTruthy());
    const alert = document.querySelector("[data-place-refused]");
    expect(alert?.textContent).toContain("Its place will not act on it");
    expect(alert?.textContent).toContain("a part of the host itself");
    const verbs = screen.getByRole("group", { name: "What to ask it" });
    expect(
      within(verbs)
        .getAllByRole("button")
        .map((b) => b.textContent),
    ).toEqual(["Check again"]);
    expect(
      [...document.querySelectorAll("[data-verb]")].map((b) => b.getAttribute("data-verb")),
    ).toEqual(["status"]);
    for (const verb of ["Status", "Logs", "Start", "Stop", "Restart"]) {
      expect(screen.queryByRole("button", { name: verb }), verb).toBeNull();
    }
    expect(button("Check again").disabled).toBe(false);
  });
});

const refused: Adoption = {
  ...adoption,
  place_refused: "this node did not find it",
  place_refused_at: "2026-11-15T10:00:00Z",
};
const shown = () =>
  within(screen.getByRole("group", { name: "What to ask it" }))
    .getAllByRole("button")
    .map((b) => b.textContent);
const reread = () => calls.filter((c) => `${c.method} ${c.path}` === ADOPTION_PATH).length;

describe("checking a refused adoption again", () => {
  it("asks its status; an answer without a refusal brings the buttons back", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, { adoptions: [refused], next: null });
    routes.set("POST /v1/discovery/adoptions/adp_1/inspect", () => {
      // The place took the map with this adoption: the platform cleared its refusal.
      routes.set(ADOPTION_PATH, { adoptions: [adoption], next: null });
      return { state: "running", detail: "found again" };
    });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Check again" }));
    await waitFor(() => expect(inspect()).toHaveLength(1));
    expect(inspect()[0]?.body).toEqual({ verb: "status" });
    expect(act()).toHaveLength(0);
    await waitFor(() => expect(shown()).toEqual(["Status", "Logs", "Start", "Stop", "Restart"]));
    expect(document.querySelector("[data-place-refused]")).toBeNull();
    expect(document.querySelector('[data-answer="status"]')?.textContent).toContain("found again");
    // The adoption is read again, so the page shows what the platform keeps now.
    await waitFor(() => expect(reread()).toBeGreaterThan(1));
  });

  it("keeps the reason, and the one action, when its place still will not act on it", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, { adoptions: [refused], next: null });
    routes.set("POST /v1/discovery/adoptions/adp_1/inspect", () =>
      problem(
        422,
        "aliases_refused",
        "the place will not act on this adopted object, so `status` was not asked for: this node did not find it",
      ),
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Check again" }));
    await screen.findByText(/still will not act on it/);
    const alert = document.querySelector("[data-place-refused]");
    expect(alert?.textContent).toContain("this node did not find it");
    expect(shown()).toEqual(["Check again"]);
    expect(button("Check again").disabled).toBe(false);
    for (const verb of ["Start", "Stop", "Restart"]) {
      expect(screen.queryByRole("button", { name: verb }), verb).toBeNull();
    }
    // A second look is still possible.
    fireEvent.click(button("Check again"));
    await waitFor(() => expect(inspect()).toHaveLength(2));
  });

  it("has no action, and says why, when its place does not offer status", async () => {
    await as(OPERATE);
    const off = "Reading adopted things is off on this server: set ONE_AGENT_ADOPTED=read.";
    routes.set(ADOPTION_PATH, {
      adoptions: [
        {
          ...refused,
          verbs: ["exec"],
          not_offered: [
            { verb: "status", why: off },
            { verb: "logs", why: off },
          ],
        },
      ],
      next: null,
    });
    show();
    await waitFor(() => expect(document.querySelector("[data-place-refused]")).toBeTruthy());
    expect(screen.queryByRole("button", { name: "Check again" })).toBeNull();
    expect(document.querySelector("[data-verb]")).toBeNull();
    const why = document.querySelector("[data-no-check]")?.textContent ?? "";
    expect(why).toContain("cannot be checked again here");
    expect(why).toContain(off);
  });

  // A check that fails: its place offline, and a server error.
  it("shows the problem, and stays enabled, when its place is offline", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, { adoptions: [refused], next: null });
    routes.set(INSPECT, () => problem(503, "source_offline", "the place is not connected"));
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Check again" }));
    await screen.findByText("The place is offline");
    expect(document.querySelector("[data-place-refused]")?.textContent).toContain(
      "this node did not find it",
    );
    expect(shown()).toEqual(["Check again"]);
    expect(button("Check again").disabled).toBe(false);
  });

  it("shows the problem, and stays enabled, on a server error", async () => {
    await as(OPERATE);
    routes.set(ADOPTION_PATH, { adoptions: [refused], next: null });
    routes.set(INSPECT, new Answer(500, {}));
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Check again" }));
    await screen.findByText("Not done");
    expect(document.querySelector("[data-place-refused]")?.textContent).toContain(
      "this node did not find it",
    );
    expect(shown()).toEqual(["Check again"]);
    expect(button("Check again").disabled).toBe(false);
  });
});

// A refusal met through a normal button. The platform records it as it answers, so the page reads
// the adoption again and shows the refused view: the reason once, and "Check again" enabled.
describe("a refusal met through a normal button", () => {
  const refusal = (verb: string) =>
    `the place will not act on this adopted object, so \`${verb}\` was not asked for: this node did not find it`;

  async function refusedView() {
    await waitFor(() => expect(document.querySelector("[data-place-refused]")).toBeTruthy());
    expect(reread()).toBeGreaterThan(1);
    expect(shown()).toEqual(["Check again"]);
    expect(button("Check again").disabled).toBe(false);
    // Said once: by the refused view, not by a second alert repeating it.
    expect(screen.getAllByText("Its place will not act on it")).toHaveLength(1);
    expect(screen.getAllByText(/this node did not find it/)).toHaveLength(1);
  }

  /** "Check again" then works: the place finds it now, and the buttons come back. */
  async function checkAgainClears() {
    routes.set(INSPECT, () => {
      routes.set(ADOPTION_PATH, { adoptions: [adoption], next: null });
      return { state: "running", detail: "found again" };
    });
    fireEvent.click(button("Check again"));
    await waitFor(() => expect(shown()).toEqual(["Status", "Logs", "Start", "Stop", "Restart"]));
    expect(document.querySelector("[data-place-refused]")).toBeNull();
    expect(document.querySelector('[data-answer="status"]')?.textContent).toContain("found again");
    for (const verb of ["Status", "Logs", "Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(false);
    }
  }

  it("Status: the reason once, and Check again enabled (also after its live topic)", async () => {
    await as(OPERATE);
    routes.set(INSPECT, () => {
      routes.set(ADOPTION_PATH, { adoptions: [refused], next: null });
      return problem(422, "aliases_refused", refusal("status"));
    });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Status" }));
    await waitFor(() => expect(inspect()).toHaveLength(1));
    // The refusal is announced on the workspace's topic, which reads the adoption again too.
    await waitFor(() => expect(live(TOPIC)).toBeGreaterThan(0));
    await refusedView();
    await checkAgainClears();
    expect(inspect()).toHaveLength(2);
  });

  it("Restart confirmed in its dialog: the same, read again by the page itself", async () => {
    await as(OPERATE);
    routes.set(ACTIONS, () => {
      routes.set(ADOPTION_PATH, { adoptions: [refused], next: null });
      return problem(422, "aliases_refused", refusal("restart"));
    });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
    fireEvent.click(
      within(await screen.findByRole("dialog")).getByRole("button", { name: "Restart" }),
    );
    await waitFor(() => expect(act()).toHaveLength(1));
    await refusedView();
    await checkAgainClears();
    // "Check again" asked status; nothing more was changed.
    expect(act()).toHaveLength(1);
    expect(inspect()).toHaveLength(1);
  });
});

// What an answer disabled lasts until the adoption is read again; the buttons then follow that
// reading, and the next press asks the place again.
describe("a disabled button after a refusal", () => {
  it("reading off (a 501) disables every verb until the adoption is read again", async () => {
    await as(OPERATE);
    routes.set(INSPECT, () =>
      problem(
        501,
        "source_unsupported",
        "this server does not let Ever One read adopted things: set ONE_AGENT_ADOPTED=read or control.",
      ),
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Status" }));
    await screen.findByText("Reading is off on this server");
    for (const verb of ["Status", "Logs", "Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(true);
    }
    // The server's owner allows reading again; the adoption is read again (its live topic).
    routes.set(INSPECT, { state: "running", detail: "read again" });
    const before = reread();
    await waitFor(() => expect(live(TOPIC)).toBeGreaterThan(0));
    await waitFor(() => expect(reread()).toBeGreaterThan(before));
    await waitFor(() => expect(button("Status").disabled).toBe(false));
    for (const verb of ["Status", "Logs", "Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(false);
    }
    fireEvent.click(button("Status"));
    await screen.findByText("read again");
  });

  it("a change not allowed (a 403) disables the changes until the adoption is read again", async () => {
    await as(OPERATE);
    routes.set(ACTIONS, () => problem(403, "forbidden", "not allowed in this workspace"));
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
    fireEvent.click(
      within(await screen.findByRole("dialog")).getByRole("button", { name: "Restart" }),
    );
    await screen.findByText("Not allowed");
    for (const verb of ["Start", "Stop", "Restart"]) {
      expect(button(verb).disabled, verb).toBe(true);
    }
    expect(button("Status").disabled).toBe(false);
    const before = reread();
    await waitFor(() => expect(live(TOPIC)).toBeGreaterThan(0));
    await waitFor(() => expect(reread()).toBeGreaterThan(before));
    await waitFor(() => expect(button("Restart").disabled).toBe(false));
    expect(button("Start").disabled).toBe(false);
    expect(button("Stop").disabled).toBe(false);
  });
});
