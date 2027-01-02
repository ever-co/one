import "./test/stub";

import { definePlugin, installPlugins, refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { createSignal, onCleanup } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { discovery, MAX_PAGES } from "./api";
import type { Adoption, Item } from "./model";
import FoundPage, { decodeParam } from "./pages/found";
import fixture from "./test/small-server.json";
import { calls, live, problem, routes, signedIn } from "./test/stub";

const READ = ["discovery:read"];
const ALL = ["discovery:read", "discovery:scan", "discovery:adopt", "discovery:operate"];

const items = (fixture.items as Item[]).map((i) =>
  i.key === "unit:nginx.service"
    ? { ...i, adopted: true, adoption: { id: "adp_1", via: null } }
    : i,
);
const gone: Item = {
  ...(items.find((i) => i.key === "container:shop-cache-1") as Item),
  id: "dsi_gone",
  key: "container:old-cache-1",
  name: "old-cache-1",
  gone_at: "2026-11-13T11:00:00Z",
};
const adoption: Adoption = {
  id: "adp_1",
  item: (items.find((i) => i.key === "unit:nginx.service") as Item).id,
  source_kind: "fixture",
  source_id: "demo-server",
  key: "unit:nginx.service",
  resource: null,
  name: "edge proxy",
  project: null,
  environment: null,
  verbs: ["status", "logs", "restart"],
  effect: "none",
  includes: [],
  adopted_by: "acc_1",
  adopted_at: "2026-11-13T11:05:00Z",
  active: true,
  released_at: null,
  released_by: null,
};

async function as(permissions: string[]) {
  routes.set("GET /v1/auth/me", signedIn(permissions));
  await refreshSession();
}

function show(url = "/discovery") {
  const history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path="/discovery" component={FoundPage} />
      <Route path="/discovery/:kind/:id" component={FoundPage} />
    </MemoryRouter>
  ));
}

/** The groups drawn, each with how many items it holds. */
const groups = () =>
  [...document.querySelectorAll("[data-group] h2")].map((h) => h.textContent as string);

/**
 * Waits until the list is drawn, by its markup. By role it would name every button on the page at
 * each look (a computed style for each element in each name): a third of a second in happy-dom,
 * half of what a test here took, and several seconds on a busy CI node.
 */
const listed = () =>
  waitFor(() => expect(document.querySelector('[data-group="apps"]')).toBeTruthy());

beforeEach(() => {
  routes.set("GET /v1/discovery/sources", {
    sources: [fixture.place],
    source_kinds: [{ kind: "fixture", title: "Fixtures" }],
    unavailable: [],
    kinds: fixture.kinds,
  });
  routes.set("GET /v1/discovery/items", (call: { path: string }) => ({
    items: call.path.includes("gone=true") ? [gone] : items,
    next: null,
  }));
  routes.set("GET /v1/discovery/adoptions", { adoptions: [adoption], next: null });
  routes.set("GET /v1/teams/current/members", []);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  calls.length = 0;
});

describe("the Found page", () => {
  it.each(["table", "card"])(
    "keeps a snapshot read-only beside its server in the %s layout",
    async (layout) => {
      vi.stubGlobal("matchMedia", () => ({
        matches: layout === "table",
        addEventListener: () => {},
        removeEventListener: () => {},
      }));
      await as(ALL);
      const place = { ...fixture.place, kind: "account.fake", id: "acc_demo", name: "Cloud lab" };
      const common = {
        ...items[0],
        source_kind: place.kind,
        source_id: place.id,
        state: "unknown",
        attrs: {},
        notes: [],
        links: [],
        role: null,
        adopted: false,
        adoption: null,
      };
      const server = {
        ...common,
        id: "dsi_host",
        kind: "cloud.server",
        key: "cloud.server:48",
        name: "web-1",
      };
      const copy = {
        ...common,
        id: "dsi_copy",
        kind: "cloud.snapshot",
        key: "cloud.snapshot:728",
        name: "Snapshot 728",
        attrs: {
          source_kind: "cloud.server",
          source_id: "48",
          region: "east",
          status: "available",
          size_gb: 10.25,
          min_disk_gb: 32,
          arch: "x86_64",
          notes: "hidden",
        },
      };
      routes.set("GET /v1/discovery/sources", {
        sources: [place],
        source_kinds: [{ kind: place.kind, title: "Test provider" }],
        unavailable: [],
        kinds: [
          { id: server.kind, title: "Server", adoptable: false, summary: [] },
          { id: copy.kind, title: "Snapshot", adoptable: false, summary: ["source_id", "region"] },
        ],
      });
      routes.set("GET /v1/discovery/items", { items: [copy, server], next: null });
      routes.set("GET /v1/discovery/items/dsi_copy", { ...copy, history: [], adoptions: [] });
      routes.set("GET /v1/discovery/adoptions", { adoptions: [], next: null });
      show("/discovery/account.fake/acc_demo");

      const name = await screen.findByText("Snapshot 728");
      expect(groups()).toEqual(["Servers and machines1", "Data1"]);
      expect(screen.getByText("web-1")).toBeTruthy();
      expect(screen.getByText(/provider’s storage prices and retention rules/)).toBeTruthy();
      const row = within(name.closest(layout === "table" ? "tr" : "li") as HTMLElement);
      expect(row.getByText("48")).toBeTruthy();
      expect(row.getByText("east")).toBeTruthy();
      expect(row.queryByRole("checkbox")).toBeNull();
      expect(screen.queryByRole("button", { name: /adopt|restore/i })).toBeNull();
      fireEvent.click(name);

      const panel = within(await screen.findByRole("dialog"));
      for (const field of [
        copy.key,
        "Server",
        "48",
        "east",
        "available",
        "10.25 GB",
        "32 GB",
        "x86_64",
      ])
        expect(panel.getByText(field)).toBeTruthy();
      expect(panel.getByText(/provider’s storage prices and retention rules/)).toBeTruthy();
      expect(panel.queryByText("hidden")).toBeNull();
      expect(panel.queryByRole("button", { name: /adopt|restore|delete/i })).toBeNull();
      expect(calls.every(({ method }) => method === "GET")).toBe(true);
    },
  );

  it("shows the place, its last scan and what was found, by group", async () => {
    await as(ALL);
    show();
    expect(await screen.findByText("Found on Demo server", { selector: "h1" })).toBeTruthy();
    const places = screen.getByRole("navigation", { name: "Places" });
    expect(within(places).getByRole("link").textContent).toMatch(/Demo server.*Online.*17 items/);
    await listed();
    expect(groups()).toEqual([
      "Apps3",
      "Databases and caches2",
      "Sites1",
      "Schedules1",
      "Open ports5",
      "Everything else5",
    ]);
    // The adopted service says so, with the adoption's name, and offers no box to tick.
    expect(screen.getByText("Adopted as edge proxy")).toBeTruthy();
    expect(screen.queryByRole("checkbox", { name: "Select nginx to adopt" })).toBeNull();
    // Notes as words, never codes.
    expect(screen.getAllByText("Failing when found").length).toBeGreaterThan(0);
    expect(screen.queryByText("found.failed")).toBeNull();
  });

  // The page follows the predicate the plan applies (the item's `refusal`), so what may never be
  // adopted offers no box to tick and says why in the plan's own words.
  it("offers no box to tick for what is never adopted, and says why in the plan's words", async () => {
    await as(ALL);
    const detail =
      "a part of the host itself (remote access, the firewall, networking, the service manager, the container engine, scheduled jobs or Ever One's own agent): it is never operated as adopted";
    const sshd = {
      ...(items.find((i) => i.key === "unit:backup.service") as Item),
      id: "dsi_sshd",
      key: "unit:sshd.service",
      name: "sshd",
      refusal: { reason: "protected", detail },
    } as Item;
    routes.set("GET /v1/discovery/items", { items: [...items, sshd], next: null });
    show();
    await listed();
    const row = screen.getByText("sshd").closest("tr") as HTMLElement;
    expect(within(row).queryByRole("checkbox")).toBeNull();
    expect(row.querySelector("[data-never-adopted]")?.textContent).toContain(detail);
    // Control: a service the predicate admits can be ticked.
    expect(screen.getByRole("checkbox", { name: "Select backup to adopt" })).toBeTruthy();
  });

  it("hides what is gone until asked, then lists it as gone", async () => {
    await as(ALL);
    show();
    await listed();
    expect(calls.some((c) => c.path.includes("gone=true"))).toBe(false);
    expect(screen.queryByText("old-cache-1")).toBeNull();
    fireEvent.click(screen.getByRole("switch", { name: "Show gone" }));
    await screen.findByText("old-cache-1");
    expect(calls.some((c) => c.path.includes("gone=true"))).toBe(true);
    const row = screen.getByText("old-cache-1").closest("tr") as HTMLElement;
    expect(within(row).getByText("Gone")).toBeTruthy();
    expect(within(row).queryByRole("checkbox")).toBeNull();
  });

  it("is read only without the scan and adopt permissions, and says why", async () => {
    await as(READ);
    show();
    await listed();
    const scan = screen.getAllByRole("button", { name: /Scan now/ })[0] as HTMLButtonElement;
    expect(scan.disabled).toBe(true);
    expect(screen.getByText(/Scanning needs the discovery:scan permission/)).toBeTruthy();
    const boxes = screen.getAllByRole("checkbox", { name: /to adopt$/ }) as HTMLInputElement[];
    expect(boxes.length).toBeGreaterThan(0);
    expect(boxes.every((b) => b.disabled)).toBe(true);
    expect((screen.getByRole("button", { name: /^Adopt/ }) as HTMLButtonElement).disabled).toBe(
      true,
    );
    expect(screen.getByText("Read only")).toBeTruthy();
  });

  it("enables scanning and adopting with the permissions (control)", async () => {
    await as(ALL);
    show();
    await listed();
    const scan = screen.getAllByRole("button", { name: /Scan now/ })[0] as HTMLButtonElement;
    expect(scan.disabled).toBe(false);
    expect(screen.queryByText(/Scanning needs the discovery:scan permission/)).toBeNull();
    const box = screen.getByRole("checkbox", { name: "Select shop to adopt" }) as HTMLInputElement;
    expect(box.disabled).toBe(false);
    fireEvent.click(box);
    await waitFor(() =>
      expect(
        (screen.getByRole("button", { name: "Adopt (1)" }) as HTMLButtonElement).disabled,
      ).toBe(false),
    );
  });

  it("lists the adoptions, and Release follows the permission", async () => {
    await as(READ);
    show("/discovery?tab=adopted");
    const row = (await screen.findAllByText("edge proxy"))[0]?.closest("tr") as HTMLElement;
    expect(row.textContent).toContain("Service");
    expect(row.textContent).toContain("Demo server");
    expect(row.textContent).toContain("you");
    expect(
      (within(row).getByRole("button", { name: "Release edge proxy" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
    cleanup();
    await as(ALL);
    show("/discovery?tab=adopted");
    const again = (await screen.findAllByText("edge proxy"))[0]?.closest("tr") as HTMLElement;
    expect(
      (within(again).getByRole("button", { name: "Release edge proxy" }) as HTMLButtonElement)
        .disabled,
    ).toBe(false);
  });

  it("says what a refused scan means", async () => {
    await as(ALL);
    routes.set("POST /v1/discovery/scans", () =>
      problem(429, "scan_rate_limited", "one on-demand scan per place every 10 seconds"),
    );
    show();
    await listed();
    fireEvent.click(screen.getAllByRole("button", { name: /Scan now/ })[0] as HTMLElement);
    expect(
      await screen.findByText("It was scanned a moment ago. Wait a few seconds and scan again."),
    ).toBeTruthy();
  });

  // A scan of a place being adopted is refused at once.
  it("says a scan waits for an adoption of its place", async () => {
    await as(ALL);
    routes.set("POST /v1/discovery/scans", () =>
      problem(409, "adoption_under_way", "an adoption of this place is under way"),
    );
    show();
    await listed();
    fireEvent.click(screen.getAllByRole("button", { name: /Scan now/ })[0] as HTMLElement);
    expect(
      await screen.findByText(
        "Something at this place is being adopted now. Scan again when the adoption is done.",
      ),
    ).toBeTruthy();
  });
});

describe("other plugins' regions (spec 081 §11)", () => {
  afterEach(() => installPlugins([]));

  it("draws a card for the place's source kind and actions on items of their kinds", async () => {
    installPlugins([
      definePlugin({
        id: "neighbour",
        name: "Neighbour",
        foundHeaders: [
          {
            id: "card",
            sourceKinds: ["fixture"],
            component: (p) => <p data-testid="card">{`card for ${p.place.kind}/${p.place.id}`}</p>,
          },
          // Control: a card for another source kind is not drawn here.
          { id: "other", sourceKinds: ["account.*"], component: () => <p>account card</p> },
        ],
        foundItemActions: [
          {
            id: "act",
            kinds: ["container"],
            component: (p) => (
              <button type="button">{`act on ${p.item.name} at ${p.place.name}`}</button>
            ),
          },
          {
            id: "broken",
            kinds: ["container"],
            component: () => {
              throw new Error("a neighbour that throws");
            },
          },
          { id: "secret", kinds: ["database"], permission: "neighbour:act", component: () => "x" },
        ],
      }),
    ]);
    await as(ALL);
    show();
    expect((await screen.findByTestId("card")).textContent).toBe("card for fixture/demo-server");
    expect(screen.queryByText("account card")).toBeNull();
    const containers = items.filter((i) => i.kind === "container");
    await screen.findAllByRole("button", { name: /^act on / });
    for (const c of containers) {
      expect(screen.getByRole("button", { name: `act on ${c.name} at Demo server` })).toBeTruthy();
    }
    // Only containers: a database row has no action (its one needs a permission not held), and
    // the action that throws leaves its row drawn.
    expect(screen.getAllByRole("button", { name: /^act on / })).toHaveLength(containers.length);
    expect(screen.getAllByText("shop-db-1").length).toBeGreaterThan(0);
  });

  /** The items whose action's drawing was disposed, by name. */
  const dropped: string[] = [];

  /** A neighbour whose action on a container holds something open, as an adopt sheet does. */
  function holding() {
    installPlugins([
      definePlugin({
        id: "neighbour",
        name: "Neighbour",
        foundItemActions: [
          {
            id: "hold",
            kinds: ["container"],
            component: (p) => {
              const [held, setHeld] = createSignal(false);
              const name = p.item.name;
              onCleanup(() => dropped.push(name));
              return (
                <button type="button" onClick={() => setHeld(true)}>
                  {held() ? `holding ${p.item.name}` : `hold ${p.item.name}`}
                </button>
              );
            },
          },
        ],
      }),
    ]);
  }

  it("draws the actions in an item's panel too", async () => {
    holding();
    await as(ALL);
    show();
    await screen.findAllByRole("button", { name: /^hold / });
    const opener = [...document.querySelectorAll("[data-row-opener]")].find(
      (b) => b.textContent === "shop-cache-1",
    ) as HTMLElement;
    fireEvent.click(opener);
    const panel = await screen.findByRole("dialog");
    expect(within(panel).getByRole("button", { name: "hold shop-cache-1" })).toBeTruthy();
    // Control: only the item's own.
    expect(within(panel).queryByRole("button", { name: "hold shop-db-1" })).toBeNull();
  });

  it("a re-read of the list keeps what an action holds, and follows its item", async () => {
    holding();
    await as(ALL);
    show();
    fireEvent.click(await screen.findByRole("button", { name: "hold shop-cache-1" }));
    expect(screen.getByRole("button", { name: "holding shop-cache-1" })).toBeTruthy();
    const reads = () => calls.filter((c) => c.path.startsWith("/v1/discovery/items?")).length;
    const before = reads();
    // The list is read again (an event on the topic), the container renamed meanwhile.
    routes.set("GET /v1/discovery/items", () => ({
      items: items.map((i) => (i.key === "container:shop-cache-1" ? { ...i, name: "cache-2" } : i)),
      next: null,
    }));
    await waitFor(() => expect(live("discovery:ws_1")).toBeGreaterThan(0));
    await waitFor(() => expect(reads()).toBeGreaterThan(before));
    expect(await screen.findByRole("button", { name: "holding cache-2" })).toBeTruthy();
    // Control: the others are as they were.
    expect(screen.getByRole("button", { name: "hold shop-db-1" })).toBeTruthy();
  });

  it("an item that leaves the list takes its actions' drawing with it", async () => {
    holding();
    await as(ALL);
    show();
    fireEvent.click(await screen.findByRole("button", { name: "hold shop-cache-1" }));
    expect(screen.getByRole("button", { name: "holding shop-cache-1" })).toBeTruthy();
    dropped.length = 0;
    // A re-read without the container: its drawing goes, what it held with it.
    const without = items.filter((i) => i.key !== "container:shop-cache-1");
    routes.set("GET /v1/discovery/items", () => ({ items: without, next: null }));
    await waitFor(() => expect(live("discovery:ws_1")).toBeGreaterThan(0));
    await waitFor(() => expect(dropped).toContain("shop-cache-1"));
    expect(screen.queryByRole("button", { name: /shop-cache-1/ })).toBeNull();
    // Control: the others' drawings stay.
    expect(dropped).not.toContain("shop-db-1");
    // Back in a later read, it is drawn anew: nothing held.
    routes.set("GET /v1/discovery/items", () => ({ items, next: null }));
    await waitFor(() => expect(live("discovery:ws_1")).toBeGreaterThan(0));
    expect(await screen.findByRole("button", { name: "hold shop-cache-1" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "holding shop-cache-1" })).toBeNull();
  });
});

describe("a list longer than the page reads", () => {
  it("stops after twelve pages and says there is more", async () => {
    await as(ALL);
    let page = 0;
    routes.set("GET /v1/discovery/adoptions", () => ({
      adoptions: [{ ...adoption, id: `adp_${++page}` }],
      next: `c${page}`,
    }));
    const listed = await discovery.adoptions();
    expect(listed.rows).toHaveLength(MAX_PAGES);
    expect(listed.truncated).toBe(true);
    // Control: a list that ends is not truncated.
    routes.set("GET /v1/discovery/adoptions", { adoptions: [adoption], next: null });
    expect(await discovery.adoptions()).toEqual({ rows: [adoption], truncated: false });
    // On the page, the count says it is not all of them.
    page = 0;
    routes.set("GET /v1/discovery/adoptions", () => ({
      adoptions: [{ ...adoption, id: `adp_${++page}` }],
      next: `c${page}`,
    }));
    show();
    expect(await screen.findByRole("tab", { name: `Adopted (${MAX_PAGES}+)` })).toBeTruthy();
  });
});

// An agent that may not open the container engine's socket leaves every scan of its place partial;
// the page says so once, with what to do.
describe("a place whose agent may not open the engine's socket", () => {
  const denied = {
    ...fixture.place,
    last_scan: {
      ...fixture.place.last_scan,
      status: "partial",
      probes: [
        { id: "engine", status: "failed", note: "the agent may not open /run/engine.sock" },
        { id: "units", status: "ok" },
      ],
    },
  };

  it("says every scan stays partial and what to do", async () => {
    await as(READ);
    routes.set("GET /v1/discovery/sources", {
      sources: [denied],
      source_kinds: [{ kind: "fixture", title: "Fixtures" }],
      unavailable: [],
      kinds: fixture.kinds,
    });
    show();
    expect(await screen.findByText("Every scan stays partial")).toBeTruthy();
    const alert = screen.getByText(/The agent may not open \/run\/engine\.sock/);
    expect(alert.textContent).toMatch(/Give the agent's user access to that socket/);
    expect(alert.textContent).toMatch(/restart the agent, then scan again/);
  });

  it("says nothing of it when the engine's probe finished", async () => {
    await as(READ);
    show();
    await listed();
    expect(screen.queryByText("Every scan stays partial")).toBeNull();
  });
});

describe("a place whose id needs encoding", () => {
  it("is found from its own address (the router hands the id percent-encoded)", async () => {
    await as(ALL);
    const odd = { ...fixture.place, id: "box one/2", name: "Box one" };
    routes.set("GET /v1/discovery/sources", {
      sources: [fixture.place, odd],
      source_kinds: [{ kind: "fixture", title: "Fixtures" }],
      unavailable: [],
      kinds: fixture.kinds,
    });
    show("/discovery/fixture/box%20one%2F2");
    expect(await screen.findByRole("heading", { level: 1, name: "Found on Box one" })).toBeTruthy();
    expect(decodeParam("box%20one%2F2")).toBe("box one/2");
    expect(decodeParam("100%")).toBe("100%");
    // The list asks for this place, encoded once.
    await waitFor(() =>
      expect(calls.some((c) => c.path.includes("source=fixture%3Abox%20one%2F2"))).toBe(true),
    );
  });
});

describe("without any place", () => {
  it("explains connect, discover, adopt and links to the servers", async () => {
    await as(ALL);
    routes.set("GET /v1/discovery/sources", {
      sources: [],
      source_kinds: [],
      unavailable: [],
      kinds: fixture.kinds,
    });
    show();
    expect(await screen.findByText("No place to look at yet")).toBeTruthy();
    expect(
      screen.getByText(/connect a server, see what runs on it, adopt what is yours/),
    ).toBeTruthy();
    expect(screen.getByRole("link", { name: "Connect a server" }).getAttribute("href")).toBe(
      "/infrastructure/servers",
    );
  });
});
