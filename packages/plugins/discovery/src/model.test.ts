import { describe, expect, it } from "vitest";
import {
  adoptable,
  adoptBody,
  adoptionWhat,
  answersTo,
  factRows,
  grouped,
  groupOf,
  hasState,
  type Item,
  type Kind,
  lastScanWords,
  linksOf,
  nameOf,
  neverAdopted,
  notesList,
  notOfferedNow,
  ownedByDatabases,
  type Plan,
  placeAttention,
  portWords,
  type Role,
  refusalWords,
  roleOf,
  roleWords,
  type Scan,
  stateView,
  summaryFacts,
  text,
  validName,
  valueWords,
  variables,
  whatItIs,
} from "./model";
import { noteWords } from "./notes";
import { item as hostile, hostileItems, LRE, LRI, NO_STRING } from "./test/hostile";
import fixture from "./test/small-server.json";

const kinds = fixture.kinds as Kind[];
const items = fixture.items as Item[];
const byKey = (key: string, list: Item[] = items) => {
  const found = list.find((i) => i.key === key);
  if (!found) throw new Error(`no ${key}`);
  return found;
};

/** An item of the fixture's shape, for the cases the demo place does not have. */
function item(key: string, over: Partial<Item> = {}): Item {
  const kind = key.slice(0, key.indexOf(":"));
  return {
    id: `dsi_${key.replace(/[^a-z0-9]/gi, "")}`,
    source_kind: "fixture",
    source_id: "demo-server",
    key,
    kind,
    name: key.slice(key.indexOf(":") + 1),
    state: "running",
    role: null,
    managed: false,
    attrs: {},
    links: [],
    notes: [],
    first_seen: null,
    last_seen: null,
    gone_at: null,
    adopted: false,
    adoption: null,
    ...over,
  };
}

describe("groups", () => {
  it("puts each item of the demo place in the group of what it is for", () => {
    const groups = Object.fromEntries(
      items.map((i) => [i.key, groupOf(i, ownedByDatabases(items))]),
    );
    expect(groups).toEqual({
      "certificate:/etc/letsencrypt/live/shop.example.com/fullchain.pem": "other",
      "container:shop-app-1": "apps",
      // A cache that no `database` item stands for is listed with the databases itself…
      "container:shop-cache-1": "data",
      // …and a database container that one stands for is "everything else": its database item
      // is the one listed with the databases.
      "container:shop-db-1": "other",
      "database:shop-db-1": "data",
      "listener:tcp/*:443": "ports",
      "listener:tcp/*:80": "ports",
      "listener:tcp/127.0.0.1:5432": "ports",
      "listener:tcp/127.0.0.1:6379": "ports",
      "listener:tcp/127.0.0.1:8080": "ports",
      "network:shop_default": "other",
      "schedule:cron/root/0": "schedules",
      "site:nginx/shop.example.com/443": "sites",
      "stack:shop": "apps",
      // A service made on this machine that matched no signature is an app, as the scan says…
      "unit:backup.service": "apps",
      // …and a recognised proxy is not.
      "unit:nginx.service": "other",
      "volume:shop_pgdata": "other",
    });
  });

  it("lists the groups in the page's order, without empty ones, with their counts", () => {
    expect(grouped(items).map((g) => [g.title, g.items.length])).toEqual([
      ["Apps", 3],
      ["Databases and caches", 2],
      ["Sites", 1],
      ["Schedules", 1],
      ["Open ports", 5],
      ["Everything else", 5],
    ]);
  });

  it("groups what an account holds by what it is, in the page's order (spec 081 §7.2)", () => {
    const held = [
      item("app.project:web", { kind: "app.project" }),
      item("dns.zone:example.com", { kind: "dns.zone" }),
      item("cloud.firewall:fw-1", { kind: "cloud.firewall" }),
      item("cloud.database:db-1", { kind: "cloud.database" }),
      item("cloud.volume:vol-1", { kind: "cloud.volume" }),
      item("cloud.snapshot:snap-1"),
      item("cloud.cluster:k-1", { kind: "cloud.cluster" }),
      item("cloud.server:4242", { kind: "cloud.server" }),
    ];
    expect(grouped(held).map((g) => [g.title, g.items.map((i) => i.key)])).toEqual([
      ["Servers and machines", ["cloud.cluster:k-1", "cloud.server:4242"]],
      ["Data", ["cloud.database:db-1", "cloud.volume:vol-1", "cloud.snapshot:snap-1"]],
      ["Network", ["cloud.firewall:fw-1"]],
      ["Zones", ["dns.zone:example.com"]],
      ["Projects", ["app.project:web"]],
    ]);
    // Control: a kind no group names still lists, under "Everything else".
    expect(groupOf(item("cloud.queue:q", { kind: "cloud.queue" }), new Set())).toBe("other");
  });

  it("keeps what Ever One made apart, and never offers it for adoption", () => {
    const ours = item("container:web-1", {
      managed: true,
      role: { class: "app", product: null, version: null, confidence: 40 },
    });
    const all = [...items, ours];
    expect(groupOf(ours, ownedByDatabases(all))).toBe("managed");
    expect(grouped(all).at(-1)?.title).toBe("Already managed by Ever One");
    expect(adoptable(ours, kinds)).toBe(false);
    // Control: the same container, not made by One, is an app one can adopt.
    const theirs = { ...ours, managed: false };
    expect(groupOf(theirs, ownedByDatabases(all))).toBe("apps");
    expect(adoptable(theirs, kinds)).toBe(true);
  });

  it("shows a gone item in its group as gone, and does not offer it", () => {
    const gone = { ...byKey("container:shop-cache-1"), gone_at: "2026-11-13T12:00:00Z" };
    expect(groupOf(gone, ownedByDatabases([...items, gone]))).toBe("data");
    expect(stateView(gone)).toMatchObject({ label: "Gone" });
    expect(adoptable(gone, kinds)).toBe(false);
    expect(adoptable(byKey("container:shop-cache-1"), kinds)).toBe(true);
  });

  it("offers only adoptable kinds that are not adopted yet", () => {
    expect(adoptable(byKey("listener:tcp/*:443"), kinds)).toBe(false);
    expect(
      adoptable(byKey("certificate:/etc/letsencrypt/live/shop.example.com/fullchain.pem"), kinds),
    ).toBe(false);
    const stack = byKey("stack:shop");
    expect(adoptable(stack, kinds)).toBe(true);
    expect(adoptable({ ...stack, adopted: true }, kinds)).toBe(false);
    expect(adoptable(item("mystery.thing:x"), kinds)).toBe(false);
  });

  // The page follows the predicate the plan applies.
  it("never offers what the predicate refuses, and says why in its words", () => {
    const detail = "a part of the host itself (remote access): it is never operated as adopted";
    const sshd = { ...byKey("unit:backup.service"), refusal: { reason: "protected", detail } };
    expect(adoptable(sshd, kinds)).toBe(false);
    expect(neverAdopted(sshd)).toBe(detail);
    // Control: what it admits may be adopted, with nothing to say.
    expect(adoptable({ ...sshd, refusal: null }, kinds)).toBe(true);
    expect(neverAdopted(byKey("unit:backup.service"))).toBe("");
  });

  it("says what each thing is, and shows no state for what does not run", () => {
    expect(whatItIs(byKey("database:shop-db-1"), kinds)).toBe("Database · PostgreSQL 16");
    expect(whatItIs(byKey("unit:nginx.service"), kinds)).toBe("Service · nginx");
    expect(whatItIs(byKey("stack:shop"), kinds)).toBe("Stack");
    expect(whatItIs(item("mystery.thing:x"), kinds)).toBe("mystery.thing");
    expect(hasState(byKey("listener:tcp/*:443"))).toBe(false);
    expect(hasState(byKey("unit:backup.service"))).toBe(true);
    expect(stateView(byKey("unit:backup.service"))).toMatchObject({
      label: "Failed",
      tone: "danger",
    });
    expect(hasState({ ...byKey("listener:tcp/*:443"), gone_at: "2026-11-13T12:00:00Z" })).toBe(
      true,
    );
  });
});

describe("facts", () => {
  it("writes published ports as host→container", () => {
    expect(portWords({ host_ip: "0.0.0.0", host: 8081, container: 80, proto: "tcp" })).toBe(
      "8081→80",
    );
    expect(portWords({ host_ip: "127.0.0.1", host: 5432, container: 5432 })).toBe(
      "127.0.0.1:5432→5432",
    );
    expect(portWords({ host_ip: "::", host: 53, container: 53, proto: "udp" })).toBe("53→53/udp");
    // The fixture's older shape: the address in the host part.
    expect(portWords({ host: "127.0.0.1:8080", container: 8080 })).toBe("127.0.0.1:8080→8080");
    expect(
      valueWords("ports", [
        { host: 80, container: 8080 },
        { host: 443, container: 8443 },
      ]),
    ).toBe("80→8080, 443→8443");
  });

  it("joins lists, and reads an object as its pairs", () => {
    expect(valueWords("services", ["app", "cache", "db"])).toBe("app, cache, db");
    expect(valueWords("enabled", true)).toBe("Yes");
    expect(valueWords("compose", { project: "shop", service: "db" })).toBe(
      "project: shop, service: db",
    );
    expect(
      valueWords("mounts", [{ type: "volume", source: "pg", target: "/data", rw: false }]),
    ).toBe("pg → /data (read only)");
    expect(valueWords("scope", "any")).toBe("every address");
    // Spec 080: where a port listens is not who can reach it.
    expect(valueWords("exposure", "unknown")).toBe("not checked");
    expect(valueWords("exposure", "public")).toBe("anywhere");
    expect(valueWords("exposure", "restricted")).toBe("some addresses only");
    expect(valueWords("exposure", "filtered")).toBe("nobody: a firewall drops it");
    expect(valueWords("exposure", "local")).toBe("this machine only");
    expect(valueWords("exposure", "private")).toBe("inside its network only");
    // `any` was never a verdict: it reads as itself.
    expect(valueWords("exposure", "any")).toBe("any");
    expect(valueWords("not_after", "2027-02-01T00:00:00Z")).toBe("2027-02-01");
  });

  it("keeps variable names and never a value, whatever shape a sender used", () => {
    const env = [
      { name: "DATABASE_URL", secret: true },
      { name: "PORT", secret: false },
      "LEGACY_TOKEN=sentinel-value-1234",
    ];
    expect(variables(env)).toEqual([
      { name: "DATABASE_URL", secret: true },
      { name: "PORT", secret: false },
      { name: "LEGACY_TOKEN", secret: false },
    ]);
    const words = valueWords("env", env);
    expect(words).toBe("DATABASE_URL, PORT, LEGACY_TOKEN");
    expect(words).not.toContain("sentinel-value-1234");
  });

  it("shows the kind's two summary facts that have a value", () => {
    expect(summaryFacts(byKey("container:shop-app-1"), kinds)).toEqual([
      ["Image", "ghcr.io/example/shop:1.4.2"],
      ["Published ports", "127.0.0.1:8080→8080"],
    ]);
    // The cache publishes no port: only its image.
    expect(summaryFacts(byKey("container:shop-cache-1"), kinds)).toEqual([["Image", "redis:7"]]);
    expect(summaryFacts(byKey("site:nginx/shop.example.com/443"), kinds)).toEqual([
      ["Names", "shop.example.com"],
      ["Served by", "nginx"],
    ]);
    expect(summaryFacts(byKey("listener:tcp/*:443"), kinds)).toEqual([
      ["Address", "*"],
      ["Port", "443"],
    ]);
  });

  it("lists every fact but the owner guess, which is said apart", () => {
    const guessed = item("listener:tcp/*:6379", { attrs: { port: 6379, owner_guessed: true } });
    expect(factRows(guessed).map((r) => r.name)).toEqual(["port"]);
  });
});

describe("provider snapshots", () => {
  const snapshot = (attrs: Record<string, unknown>) =>
    item("cloud.snapshot:231", { state: "unknown", attrs });
  const kind: Kind = {
    id: "cloud.snapshot",
    title: "Snapshot",
    plural: "Snapshots",
    description: "",
    verbs: [],
    summary: ["source_id", "region", "created_at"],
    adoptable: false,
  };

  it("uses the provider's source and summary order without offering server controls", () => {
    const copy = snapshot({
      source_kind: "cloud.volume",
      source_id: "vol-42",
      region: "east",
      created_at: "2026-03-16T04:30:12.123456+02:00",
      expires_at: "2026-04-16T02:30:12Z",
    });
    expect(whatItIs(copy, [])).toBe("Snapshot");
    expect(adoptable(copy, [{ ...kind, adoptable: true }])).toBe(false);
    expect(hasState(copy)).toBe(false);
    expect(hasState({ ...copy, gone_at: "2026-04-16T02:30:12Z" })).toBe(true);
    expect(summaryFacts(copy, [kind])).toEqual([
      ["Source ID", "vol-42"],
      ["Region", "east"],
    ]);
    expect(factRows(copy).map((row) => row.value)).toEqual([
      "Volume",
      "vol-42",
      "east",
      new Date("2026-03-16T02:30:12.123Z").toLocaleString(),
      new Date("2026-04-16T02:30:12Z").toLocaleString(),
    ]);
  });

  it("distinguishes known storage units, minimum disk and a list of regions", () => {
    const copy = snapshot({ size_gb: 1.25, min_disk_gb: 20, regions: ["east", "west"] });
    expect(factRows(copy).map(({ label, value }) => [label, value])).toEqual([
      ["Regions", "east, west"],
      ["Size", "1.25 GB"],
      ["Minimum disk", "20 GB"],
    ]);
    expect(summaryFacts(copy, [kind])).toEqual([
      ["Regions", "east, west"],
      ["Size", "1.25 GB"],
    ]);
    expect(summaryFacts(snapshot({ size_gib: 8 }), [kind])).toEqual([["Size", "8 GiB"]]);
    expect(summaryFacts(snapshot({ size_bytes: 4096 }), [])).toEqual([["Size", "4096 bytes"]]);
    expect(factRows(snapshot({}))).toEqual([]);
  });

  it("omits additional or malformed metadata even when requested in the summary", () => {
    const copy = snapshot({
      source_kind: "cloud.bucket",
      source_id: 7,
      region: " ",
      regions: ["east", { name: "west" }],
      arch: ["x86"],
      status: "bad value",
      size_bytes: 0.25,
      size_gb: -1,
      size_gib: "2",
      min_disk_gb: 1.5,
      notes: "private",
      one_node: "srv_1",
      created_at: "2026-01-02T03:04:05",
      expires_at: "2026-02-29T00:00:00Z",
    });
    expect(factRows(copy)).toEqual([]);
    expect(summaryFacts(copy, [{ ...kind, summary: Object.keys(copy.attrs) }])).toEqual([]);
  });
});

describe("links", () => {
  it("follows a site to what it sends traffic to, and back", () => {
    const site = byKey("site:nginx/shop.example.com/443");
    const out = linksOf(site, items).map((l) => [l.rel, l.direction, l.target?.name]);
    expect(out).toEqual([
      ["routes_to", "out", "127.0.0.1:8080"],
      ["routes_to", "out", "shop-app-1"],
      ["secured_by", "out", "shop.example.com"],
    ]);
    const app = linksOf(byKey("container:shop-app-1"), items);
    expect(app.filter((l) => l.direction === "in").map((l) => [l.rel, l.target?.name])).toEqual([
      ["owned_by", "127.0.0.1:8080"],
      ["routes_to", "shop.example.com"],
    ]);
  });
});

describe("scans, plans and adoptions in words", () => {
  const now = Date.parse("2026-11-13T12:03:00Z");
  const scan = (over: Partial<Scan>): Scan => ({
    id: "scn_1",
    source_kind: "fixture",
    source_id: "demo-server",
    requested_by: "acc_1",
    started_at: "2026-11-13T12:00:00Z",
    finished_at: "2026-11-13T12:00:00Z",
    status: "ok",
    error: null,
    items: 42,
    found: 2,
    changed: 1,
    gone: 0,
    back: 0,
    first_scan: false,
    truncated: false,
    ...over,
  });

  it("says when a place was scanned and what came of it", () => {
    expect(lastScanWords(scan({}), now)).toBe("scanned 3 minutes ago, 42 items, 2 new, 1 changed");
    expect(lastScanWords(scan({ first_scan: true }), now)).toBe(
      "scanned 3 minutes ago, 42 items, the first look",
    );
    expect(lastScanWords(null, now)).toBe("not scanned yet");
    expect(
      lastScanWords(
        scan({ status: "failed", error: { reason: "source_offline", detail: null } }),
        now,
      ),
    ).toMatch(/the scan failed: the place cannot be reached now/);
  });

  it("says what to do when the agent may not open the engine's socket", () => {
    const denied = { id: "engine", status: "failed", note: "the agent may not open /run/x.sock" };
    expect(
      placeAttention(scan({ status: "partial", probes: [denied, { id: "units", status: "ok" }] })),
    ).toEqual({ socket: "/run/x.sock" });
    expect(
      placeAttention(
        scan({
          status: "partial",
          probes: [
            {
              id: "engine",
              status: "failed",
              note: "the agent may not open the container engine socket",
            },
          ],
        }),
      ),
    ).toEqual({ socket: "the container engine socket" });
  });

  it("says nothing for another failure, a finished scan, a running one or none", () => {
    const silent = {
      id: "engine",
      status: "failed",
      note: "no container engine answers on the socket",
    };
    const gone = {
      id: "engine",
      status: "failed",
      note: "the container engine socket /run/x.sock is gone since the last scan (the engine may be restarting)",
    };
    expect(placeAttention(scan({ status: "partial", probes: [silent] }))).toBeNull();
    expect(placeAttention(scan({ status: "partial", probes: [gone] }))).toBeNull();
    expect(placeAttention(scan({ probes: [{ id: "engine", status: "ok" }] }))).toBeNull();
    expect(placeAttention(scan({}))).toBeNull();
    expect(placeAttention(scan({ probes: null }))).toBeNull();
    const skipped = { id: "engine", status: "skipped", note: "the agent may not open /x" };
    expect(placeAttention(scan({ probes: [skipped] }))).toBeNull();
    const denied = { id: "engine", status: "failed", note: "the agent may not open /x" };
    expect(placeAttention(scan({ status: "running", probes: [denied] }))).toBeNull();
    expect(placeAttention(null)).toBeNull();
  });

  it("says status only for an observe-only item, and why not more", () => {
    const words = answersTo(
      {
        verbs: ["status"],
        missing: [
          { verb: "start", why: "observe_only" },
          { verb: "stop", why: "observe_only" },
        ],
      },
      "pm2",
    );
    expect(words.line).toBe("Status only");
    expect(words.observeOnly).toBe(true);
    expect(words.reason).toBe("it is kept running by pm2, which Ever One can watch but not drive");
    // A process answers to its status only anyway: its note says why.
    const proc = answersTo({ verbs: ["status"], missing: [], notes: ["manager.observe_only"] });
    expect(proc.line).toBe("Status only");
    expect(proc.reason).toMatch(/started by hand/);
    expect(words.missing).toEqual([
      {
        why: "it is kept running by pm2, which Ever One can watch but not drive",
        verbs: "start, stop",
      },
    ]);
    // Control: a source that cannot do some verbs is not "status only".
    const stack = answersTo({
      verbs: ["status", "logs", "restart"],
      missing: [{ verb: "start", why: "source_cannot" }],
    });
    expect(stack.line).toBe("Status, logs, restart");
    expect(stack.observeOnly).toBe(false);
  });

  it("words every refusal", () => {
    const listener = kinds.find((k) => k.id === "listener");
    expect(refusalWords("not_adoptable", listener)).toBe(
      "Open ports describe other things and are not adopted on their own.",
    );
    expect(refusalWords("item_gone")).toBe("It is gone from the place.");
    expect(refusalWords("kind_unknown")).toMatch(/does not know this kind/);
    expect(refusalWords("managed_by_ever_one")).toMatch(/manages it already/);
    expect(refusalWords("already_adopted")).toBe("It is adopted already.");
    // What a server's agent never acts on is refused up front, with why, in the plan's own words
    // (`detail`); the page keeps no copy of them.
    const detail = "a part of the host itself (remote access): it is never operated as adopted";
    expect(refusalWords("protected", undefined, detail)).toBe(detail);
    expect(refusalWords("part_of_the_system", undefined, "it is a part of the system")).toBe(
      "it is a part of the system",
    );
    expect(refusalWords("protected")).not.toMatch(/part of the host itself/);
  });

  it("adopts the planned items with the plan's digest and only the names changed", () => {
    const plan: Plan = {
      plans: [
        {
          item: "stack:shop",
          item_id: "dsi_stack",
          kind: "stack",
          name: "shop",
          effect: "none",
          verbs: ["status"],
          missing: [],
          source_kind: "fixture",
          source_id: "demo-server",
          changes_at_place: "nothing",
        },
        {
          item: "unit:nginx.service",
          item_id: "dsi_nginx",
          kind: "unit",
          name: "nginx",
          effect: "none",
          verbs: ["status"],
          missing: [],
          source_kind: "fixture",
          source_id: "demo-server",
          changes_at_place: "nothing",
        },
      ],
      refused: [
        {
          item_id: "dsi_port",
          item: "listener:tcp/*:443",
          kind: "listener",
          reason: "not_adoptable",
        },
      ],
      digest: "abc123",
    };
    expect(adoptBody(plan, { dsi_stack: "shop", dsi_nginx: "  edge proxy " })).toEqual({
      items: ["dsi_stack", "dsi_nginx"],
      digest: "abc123",
      names: { dsi_nginx: "edge proxy" },
    });
    expect(adoptBody(plan, {})).toEqual({ items: ["dsi_stack", "dsi_nginx"], digest: "abc123" });
  });

  it("checks a name and says what an adoption covers", () => {
    expect(validName("edge proxy")).toBeNull();
    expect(validName("   ")).toBe("Give it a name.");
    expect(validName("a".repeat(201))).toBe("At most 200 characters.");
    expect(validName("tab\there")).toBe("Only printable characters.");
    expect(adoptionWhat("stack:shop", ["container:shop-app-1", "container:shop-db-1"], kinds)).toBe(
      "Stack, with 2 containers",
    );
    expect(adoptionWhat("unit:nginx.service", [], kinds)).toBe("Service");
  });
});

describe("data from a hostile place", () => {
  const all = hostileItems();
  const find = (key: string) => {
    const found = all.find((i) => i.key === key);
    if (!found) throw new Error(key);
    return found;
  };
  /** Every string a helper made of the item, or what it threw. */
  const words = (i: Item): unknown[] => [
    whatItIs(i, kinds),
    ...summaryFacts(i, kinds).flat(),
    ...factRows(i).flatMap((r) => [r.label, valueWords(r.name, r.value)]),
    ...linksOf(i, all).map((l) => l.rel),
    nameOf(i),
    ...notesList(i).flatMap((n) => [noteWords(n, i.kind).label, noteWords(n, i.kind).explain]),
  ];

  it("never hands a built-in of Object.prototype on as a word", () => {
    // Before: `SCOPE_WORDS["valueOf"]` was Object.prototype.valueOf, drawn by calling it.
    expect(summaryFacts(find("listener:tcp/*:22"), kinds)).toEqual([
      ["Port", "22"],
      ["Listens on", "valueOf"],
    ]);
    expect(valueWords("scope", "valueOf")).toBe("valueOf");
    expect(valueWords("exposure", "valueOf")).toBe("valueOf");
    expect(valueWords("scope", "any")).toBe("every address");
    // Before: CLASS_WORDS["constructor"] was Object, and the panel threw on `.toLowerCase()`.
    expect(roleWords(roleOf(find("container:ctor")) as Role)).toBe("constructor · x");
    expect(whatItIs(find("container:ctor-product"), kinds)).toBe("Container · constructor 1");
    expect(roleWords(roleOf(find("unit:proto.service")) as Role)).toBe(
      "__proto__ · hasOwnProperty",
    );
    for (const i of all) {
      for (const w of words(i)) expect(typeof w, `${i.key}: ${String(w)}`).toBe("string");
      for (const w of words(i)) expect(String(w)).not.toContain("[native code]");
    }
  });

  it("turns objects whose toString is data into text without calling it", () => {
    // Before: String() and template literals threw "Cannot convert object to primitive value".
    expect(text(NO_STRING)).toBe('{"toString":0}');
    expect(portWords({ host: NO_STRING, container: 80 })).toBe('{"toString":0}→80');
    expect(valueWords("mounts", [{ type: NO_STRING, target: NO_STRING }])).toBe(
      '{"toString":0} → {"toString":0}',
    );
    const note = noteWords({ code: "port.public", level: "critical", data: { port: NO_STRING } });
    expect(note.explain).toContain('Port {"toString":0}');
    expect(() => all.map(words)).not.toThrow();
  });

  it("reads a value of the wrong type as text, or as nothing", () => {
    const strings = find("container:strings");
    expect(valueWords("ports", strings.attrs.ports)).toBe("8080");
    // A list of variables that came as text shows nothing: never a value.
    expect(valueWords("env", strings.attrs.env)).toBe("");
    expect(JSON.stringify(words(strings))).not.toContain("sentinel-value-1234");
    expect(valueWords("mounts", "/data")).toBe("/data");
    expect(summaryFacts(strings, kinds)).toEqual([["Published ports", "8080"]]);
    const nulls = find("container:nulls");
    expect(factRows(nulls)).toEqual([]);
    expect(linksOf(nulls, all)).toEqual([]);
    expect(notesList(nulls)).toEqual([]);
    expect(roleOf(nulls)).toBeNull();
    expect(whatItIs(nulls, kinds)).toBe("Container");
    expect(nameOf(find("container:noname"))).toBe("container:noname");
    expect(whatItIs(find("mystery.thing:x"), kinds)).toBe("mystery.thing");
    expect(stateView(find("mystery.thing:x")).label).toBe("Unknown");
  });

  it("leaves out a link to itself and a malformed one, and keeps a link to a missing key", () => {
    const links = linksOf(find("container:loops"), all);
    expect(links.map((l) => [l.rel, l.key, l.target])).toEqual([
      ["routes_to", "container:nowhere", undefined],
    ]);
  });

  it("drops the characters that reverse a line, and bounds long text", () => {
    expect(nameOf(find("container:rlo"))).toBe("evilgnp.exe");
    expect(text(`a${LRI}b${LRE}c`)).toBe("abc");
    const long = text({ x: "y".repeat(1000) });
    expect(long.length).toBeLessThanOrEqual(200);
    const cyclic: Record<string, unknown> = {};
    cyclic.self = cyclic;
    expect(text(cyclic)).toBe("");
    expect(text(Symbol("s"))).toBe("");
    expect([text(null), text(undefined), text(3), text(false)]).toEqual(["", "", "3", "false"]);
  });

  it("groups every hostile item", () => {
    const groups = grouped([...items, ...all]);
    expect(groups.reduce((n, g) => n + g.items.length, 0)).toBe(items.length + all.length);
    expect(groupOf(find("container:nulls"), new Set())).toBe("apps");
  });
});

describe("grouping a large place", () => {
  it("groups 5,000 items with 64 links each in well under half a second", () => {
    const many: Item[] = [];
    for (let n = 0; n < 2500; n++) {
      many.push(
        hostile(`container:db-${n}`, {
          role: {
            class: n % 2 ? "cache" : "database",
            product: "postgres",
            version: "16",
            confidence: 90,
          },
        }),
      );
    }
    for (let n = 0; n < 2500; n++) {
      // Each database item stands for one even container, and links 63 other keys besides.
      const links = Array.from({ length: 64 }, (_, k) => ({
        rel: k === 0 ? "owned_by" : "joins",
        to: k === 0 ? `container:db-${(n * 2) % 2500}` : `network:n${k}`,
      }));
      many.push(hostile(`database:d-${n}`, { links }));
    }
    const started = performance.now();
    const groups = grouped(many);
    const took = performance.now() - started;
    expect(took).toBeLessThan(500);
    const of = (id: string) => groups.find((g) => g.id === id)?.items.length ?? 0;
    // 1,250 even containers have a database item: "everything else"; the 1,250 odd ones join
    // the 2,500 database items with the databases.
    expect(of("other")).toBe(1250);
    expect(of("data")).toBe(2500 + 1250);
    expect(groupOf(many[0] as Item, ownedByDatabases(many))).toBe("other");
    expect(groupOf(many[1] as Item, ownedByDatabases(many))).toBe("data");
  });
});

describe("what a place offers", () => {
  it("says, in the place's words, what would allow a verb it does not offer", () => {
    const allow =
      "Control of adopted things is off on this server. To allow it, set ONE_AGENT_ADOPTED=control.";
    const words = answersTo({
      verbs: ["status", "logs"],
      missing: [
        { verb: "start", why: "not_offered", detail: allow },
        { verb: "stop", why: "not_offered", detail: allow },
        { verb: "reload", why: "source_cannot" },
      ],
    });
    expect(words.line).toBe("Status, logs");
    expect(words.missing).toEqual([
      { why: allow.replace(/\.$/, ""), verbs: "start, stop" },
      { why: "this place cannot do that yet", verbs: "reload" },
    ]);
    // Without its words, still said.
    expect(
      answersTo({ verbs: [], missing: [{ verb: "stop", why: "not_offered" }] }).missing,
    ).toEqual([{ why: "this place does not offer it now", verbs: "stop" }]);
  });

  it("groups what an adopted thing's place does not offer now by why", () => {
    expect(
      notOfferedNow({
        not_offered: [
          { verb: "start", why: "Control is off." },
          { verb: "stop", why: "Control is off." },
          { verb: "reload", why: "It cannot reload a unit there." },
        ],
      }),
    ).toEqual([
      { why: "Control is off.", verbs: "start, stop" },
      { why: "It cannot reload a unit there.", verbs: "reload" },
    ]);
    expect(notOfferedNow({})).toEqual([]);
  });
});
