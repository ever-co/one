/**
 * What the discovery API answers (spec 080 §5), and the pure rules the Found page draws with:
 * which group an item belongs to, how its facts read, what a plan and a refusal say in words.
 * No DOM here, so each rule is tested on its own.
 */

// ── The API's shapes ────────────────────────────────────────────────────────

/** A scan as `GET /v1/discovery/scans` and the sources list show it. */
export interface Scan {
  id: string;
  source_kind: string;
  source_id: string;
  requested_by: string;
  started_at: string | null;
  finished_at: string | null;
  status: "running" | "ok" | "partial" | "failed" | string;
  error: { reason: string; detail: string | null } | null;
  items: number;
  found: number;
  changed: number;
  gone: number;
  back: number;
  first_scan: boolean;
  truncated: boolean;
  /** How each probe of the scan ended; an older answer may leave it out. */
  probes?: ProbeReport[] | null;
}

/** How one probe of a scan ended (`probes` of a scan). */
export interface ProbeReport {
  id: string;
  status: "ok" | "skipped" | "failed" | "timed_out" | string;
  items?: number;
  took_ms?: number;
  /** The probe's own words, when it says why it did not finish. */
  note?: string | null;
}

/** One place a source can scan (a server with the agent, a fixture, later a cluster). */
export interface Place {
  kind: string;
  /** The source's title ("Servers", "Fixtures"); `null` when its plugin is off. */
  title: string | null;
  id: string;
  name: string;
  /** `null` for a place scanned before that its source does not list now. */
  online: boolean | null;
  detail: string;
  listed: boolean;
  last_scan: Scan | null;
}

/** An item kind as the registry describes it. */
export interface Kind {
  id: string;
  title: string;
  plural: string;
  description: string;
  adoptable: boolean;
  verbs: string[];
  summary: string[];
}

export interface SourcesAnswer {
  sources: Place[];
  source_kinds: { kind: string; title: string }[];
  unavailable: { kind: string; reason: string }[];
  kinds: Kind[];
}

export interface Role {
  class: string;
  product: string | null;
  version: string | null;
  confidence: number | null;
}

export interface Note {
  code: string;
  level?: "info" | "warning" | "critical" | string;
  data?: Record<string, unknown>;
}

export interface Link {
  rel: string;
  to: string;
}

/** One found thing (`GET /v1/discovery/items`). */
export interface Item {
  id: string;
  source_kind: string;
  source_id: string;
  key: string;
  kind: string;
  name: string;
  state: "running" | "stopped" | "failed" | "unknown" | string;
  role: Role | null;
  managed: boolean;
  attrs: Record<string, unknown>;
  links: Link[];
  notes: Note[];
  probe?: string;
  first_seen: string | null;
  last_seen: string | null;
  gone_at: string | null;
  adopted: boolean;
  /** The adoption in force: its own (`via: null`) or the one of what it came with (`includes`). */
  adoption: { id: string; via: string | null } | null;
  /**
   * Why it may never be adopted: the predicate the plan and the server's agent apply, with its
   * reason in words to show as they are; `null` when it may be.
   */
  refusal?: { reason: string; detail: string } | null;
}

/** One event of an item's history. */
export interface ItemEvent {
  kind: "found" | "changed" | "gone" | "back" | "noted" | string;
  changed: string[];
  first_scan: boolean;
  scan: string | null;
  at: string | null;
}

/** An adoption record (`GET /v1/discovery/adoptions`). */
export interface Adoption {
  id: string;
  item: string;
  source_kind: string;
  source_id: string;
  key: string;
  resource: string | null;
  name: string;
  project: string | null;
  environment: string | null;
  /** What it answers to at its place now. */
  verbs: string[];
  /** What its place does not carry out now, each with why in the place's words. */
  not_offered?: { verb: string; why: string }[];
  /** Why its place will not act on it, as the place said it; `null` while it does. */
  place_refused?: string | null;
  place_refused_at?: string | null;
  effect: string;
  includes: string[];
  adopted_by: string;
  adopted_at: string | null;
  active: boolean;
  released_at: string | null;
  released_by: string | null;
}

/** `GET /v1/discovery/items/{id}`: the item with its history and adoptions. */
export interface ItemDetail extends Item {
  history: ItemEvent[];
  adoptions: Adoption[];
}

/** One item's plan (`POST /v1/discovery/plans`). */
export interface PlanEntry {
  item: string;
  item_id: string;
  kind: string;
  name: string;
  effect: string;
  verbs: string[];
  includes?: string[];
  notes?: string[];
  /** The kind's verbs it will not answer to; `detail` says, for `not_offered`, what allows it. */
  missing: { verb: string; why: string; detail?: string }[];
  source_kind: string;
  source_id: string;
  changes_at_place: string;
}

export interface Refused {
  item_id: string;
  item: string;
  kind: string;
  reason: string;
  /** Why, in words to show as they are, for what may never be adopted. */
  detail?: string;
}

export interface Plan {
  plans: PlanEntry[];
  refused: Refused[];
  digest: string;
}

// ── Text from a place ───────────────────────────────────────────────────────
//
// What a scan found comes from a machine Ever One does not control. The server bounds and cleans
// it, but its JSON values may be any shape: an object where a word is expected, a key that is the
// name of a built-in (`constructor`, `valueOf`), an object whose `toString` is a number. The page
// turns every such value into text through `text`, and looks words up through `lookup`, so nothing
// that arrives as data is ever called.

/** The bidirectional embedding, override and isolate controls (U+202A–U+202E, U+2066–U+2069). */
const BIDI = /[\u202A-\u202E\u2066-\u2069]/g;

/** The longest text one value becomes on screen. */
const MAX_TEXT = 200;

/**
 * Any value as text: strings, numbers and booleans as they are; anything else as its JSON, cut to
 * 200 characters; nothing for `null`, `undefined` and what has no JSON. Never calls a method of
 * the value, and drops the characters that reverse the direction of the text around them.
 */
export function text(value: unknown): string {
  let out: string;
  if (typeof value === "string") out = value;
  else if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
    out = String(value);
  } else if (value === null || value === undefined) out = "";
  else {
    try {
      const json = JSON.stringify(value);
      out = typeof json === "string" ? json : "";
    } catch {
      out = "";
    }
    if (out.length > MAX_TEXT) out = `${out.slice(0, MAX_TEXT - 1)}…`;
  }
  return out.replace(BIDI, "");
}

/** `dictionary`'s own word for `key`, never a built-in of `Object.prototype`. */
export function lookup<T>(dictionary: Record<string, T>, key: unknown): T | undefined {
  return typeof key === "string" && Object.hasOwn(dictionary, key) ? dictionary[key] : undefined;
}

/** A plain object's own entries; nothing for anything else (an array, a string, `null`). */
export function record(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

/** A list, or nothing when the value is not one. */
export function list(value: unknown): unknown[] {
  return Array.isArray(value) ? value : [];
}

/** An item's facts, whatever the API answered for them. */
export function attrsOf(item: Pick<Item, "attrs">): Record<string, unknown> {
  return record(item.attrs);
}

/** An item's links that are well formed (a relation and a key, both text). */
export function linksList(item: Pick<Item, "links">): Link[] {
  return list(item.links).filter(
    (l): l is Link =>
      l !== null &&
      typeof l === "object" &&
      typeof (l as Link).rel === "string" &&
      typeof (l as Link).to === "string",
  );
}

/** An item's notes that are well formed (a code that is text). */
export function notesList(item: Pick<Item, "notes">): Note[] {
  return list(item.notes).filter(
    (n): n is Note => n !== null && typeof n === "object" && typeof (n as Note).code === "string",
  );
}

/** An item's name for people: its own, or its key when the name is empty. */
export function nameOf(item: Pick<Item, "name" | "key">): string {
  return text(item.name).trim() || text(item.key) || "(no name)";
}

// ── Places ──────────────────────────────────────────────────────────────────

/** A place's address in the console: `/discovery/<kind>/<id>`. */
export function placeHref(place: { kind: string; id: string }): string {
  return `/discovery/${encodeURIComponent(text(place.kind))}/${encodeURIComponent(text(place.id))}`;
}

/** The place as the API's `source` filter names it: `<kind>:<id>`. */
export function sourceParam(place: { kind: string; id: string }): string {
  return `${text(place.kind)}:${text(place.id)}`;
}

/** What kind of place it is, in the words the plan's first line uses. */
export function placeWord(value: string): string {
  const kind = text(value);
  if (kind.startsWith("k8s") || kind === "kubernetes" || kind === "cluster") return "cluster";
  if (kind.startsWith("account")) return "account";
  return "server";
}

/** "3 minutes ago", "just now", "2 days ago". */
export function ago(at: string | null | undefined, now: number): string {
  if (!at) return "never";
  const then = Date.parse(at);
  if (Number.isNaN(then)) return "at an unknown time";
  const seconds = Math.max(0, Math.round((now - then) / 1000));
  if (seconds < 45) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes} minute${minutes === 1 ? "" : "s"} ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 36) return `${hours} hour${hours === 1 ? "" : "s"} ago`;
  const days = Math.round(hours / 24);
  return `${days} day${days === 1 ? "" : "s"} ago`;
}

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

/** A place's last scan in one line: "scanned 3 minutes ago, 42 items, 2 new". */
export function lastScanWords(scan: Scan | null, now: number): string {
  if (!scan) return "not scanned yet";
  if (scan.status === "running") return "scanning now";
  const when = `scanned ${ago(scan.finished_at ?? scan.started_at, now)}`;
  if (scan.status === "failed") {
    return `${when}, the scan failed${scan.error ? `: ${scanErrorWords(scan.error.reason)}` : ""}`;
  }
  const parts = [when, plural(scan.items, "item")];
  if (scan.first_scan) parts.push("the first look");
  else {
    if (scan.found > 0) parts.push(`${scan.found} new`);
    if (scan.back > 0) parts.push(`${scan.back} back`);
    if (scan.changed > 0) parts.push(`${scan.changed} changed`);
    if (scan.gone > 0) parts.push(`${scan.gone} gone`);
  }
  if (scan.status === "partial") parts.push("some probes did not finish");
  return parts.join(", ");
}

/**
 * How the engine probe's note begins when the agent may not open the container engine's socket
 * (the probe's `denied` words in `crates/probes/engine`).
 */
const MAY_NOT_OPEN = "the agent may not open ";

/**
 * What a person must do before a place's scans can finish, by its last scan; `null` when nothing.
 * Today one thing: the agent may not open the container engine's socket, so every scan stays
 * partial until it may (`socket`: the socket's path, or how the probe named it).
 */
export function placeAttention(scan: Scan | null): { socket: string } | null {
  if (!scan || scan.status === "running") return null;
  for (const probe of list(scan.probes)) {
    const report = record(probe);
    const note = text(report.note);
    if (report.status === "failed" && note.startsWith(MAY_NOT_OPEN)) {
      return { socket: note.slice(MAY_NOT_OPEN.length) || "the container engine socket" };
    }
  }
  return null;
}

/** A past scan's state, in the console's status vocabulary. */
export function scanState(status: unknown): {
  tone: "neutral" | "success" | "warning" | "danger";
  label: string;
} {
  switch (status) {
    case "ok":
      return { tone: "success", label: "Done" };
    case "partial":
      return { tone: "warning", label: "Partly done" };
    case "failed":
      return { tone: "danger", label: "Failed" };
    case "running":
      return { tone: "neutral", label: "Scanning" };
    default:
      return { tone: "neutral", label: text(status) || "Unknown" };
  }
}

/** What a past scan found, in words: "42 items, 2 new, 1 gone", "the first look, 17 items". */
export function scanCounts(scan: Scan): string {
  const n = (value: unknown) => (typeof value === "number" && Number.isFinite(value) ? value : 0);
  if (scan.status === "failed") {
    const reason = record(scan.error).reason;
    return reason ? `Failed: ${scanErrorWords(reason)}` : "Failed.";
  }
  const parts = [plural(n(scan.items), "item")];
  if (scan.first_scan === true) parts.unshift("the first look");
  else {
    if (n(scan.found) > 0) parts.push(`${n(scan.found)} new`);
    if (n(scan.back) > 0) parts.push(`${n(scan.back)} back`);
    if (n(scan.changed) > 0) parts.push(`${n(scan.changed)} changed`);
    if (n(scan.gone) > 0) parts.push(`${n(scan.gone)} gone`);
    if (parts.length === 1) parts.push("nothing changed");
  }
  if (scan.truncated === true) parts.push("more than an inventory carries");
  const words = parts.join(", ");
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/**
 * Who asked for a scan: the schedule, the agent's first link, a change the agent saw (spec 080), or
 * a person (by `person`).
 */
export function requesterWords(requestedBy: unknown, person: (account: string) => string): string {
  const who = text(requestedBy);
  if (who === "schedule") return "On schedule";
  if (who === "connect") return "When its agent linked";
  if (who === "change") return "When something changed there";
  return who ? `By ${person(who)}` : "";
}

/** Why a scan could not run, in words (a problem's `reason`, or its kind with dashes). */
export function scanErrorWords(reason: unknown): string {
  switch (text(reason).replace(/-/g, "_")) {
    case "scan_rate_limited":
      return "it was scanned a moment ago. Wait a few seconds and scan again.";
    case "scan_running":
      return "a scan of this place is running now. Its result shows here when it ends.";
    case "adoption_under_way":
      return "something at this place is being adopted now. Scan again when the adoption is done.";
    case "source_offline":
      return "the place cannot be reached now: its agent is not connected. Scan again once it is back.";
    case "source_unsupported":
      return "the agent on this place is too old to scan. Update the agent, then scan again.";
    case "source_refused":
      return "the place refused the scan.";
    case "source_invalid":
    case "inventory_invalid":
      return "the place answered with something that is not a valid list of what runs there.";
    case "inventory_too_large":
      return "the place reported more than 5,000 things; the first 5,000 are kept.";
    default:
      return "the scan did not finish.";
  }
}

// ── Items: state, what it is, groups ───────────────────────────────────────

/** An item's state for `StatusChip`: the resource vocabulary's words where they fit. */
export function stateView(item: Pick<Item, "state" | "gone_at">): {
  tone: "neutral" | "success" | "danger";
  label: string;
  icon: "dot" | "check" | "error" | "stopped" | "dashed" | "canceled";
} {
  if (item.gone_at) return { tone: "neutral", label: "Gone", icon: "canceled" };
  return runState(item.state);
}

/** Kinds that have no notion of running (a port, a certificate, a volume): no state to show. */
const STATELESS = new Set([
  "listener",
  "certificate",
  "volume",
  "network",
  "schedule",
  "cloud.snapshot",
]);

/** Whether the item's state says anything: a gone item, or one of a kind that runs. */
export function hasState(item: Pick<Item, "kind" | "state" | "gone_at">): boolean {
  return Boolean(item.gone_at) || item.state !== "unknown" || !STATELESS.has(item.kind);
}

function runState(state: string): ReturnType<typeof stateView> {
  switch (state) {
    case "running":
      return { tone: "success", label: "Running", icon: "check" };
    case "stopped":
      return { tone: "neutral", label: "Stopped", icon: "stopped" };
    case "failed":
      return { tone: "danger", label: "Failed", icon: "error" };
    default:
      return { tone: "neutral", label: "Unknown", icon: "dashed" };
  }
}

/** Products as people write them. */
const PRODUCT_WORDS: Record<string, string> = {
  postgres: "PostgreSQL",
  mysql: "MySQL",
  mariadb: "MariaDB",
  mongodb: "MongoDB",
  redis: "Redis",
  valkey: "Valkey",
  memcached: "Memcached",
  nginx: "nginx",
  caddy: "Caddy",
  apache: "Apache",
  traefik: "Traefik",
  haproxy: "HAProxy",
  rabbitmq: "RabbitMQ",
  elasticsearch: "Elasticsearch",
  minio: "MinIO",
};

const CLASS_WORDS: Record<string, string> = {
  app: "App",
  database: "Database",
  cache: "Cache",
  queue: "Queue",
  proxy: "Proxy",
  web: "Web server",
  mail: "Mail",
  monitoring: "Monitoring",
  storage: "Storage",
  tunnel: "Tunnel",
  search: "Search",
  system: "System",
};

/** What an item is: "Container · PostgreSQL 16", "Service · Proxy", "Open port". */
export function whatItIs(item: Pick<Item, "kind" | "role">, kinds: Kind[]): string {
  const kind = kindTitle(item.kind, kinds);
  const role = roleOf(item);
  if (!role) return kind;
  const product = productWords(role);
  const detail = product
    ? [product, text(role.version)].filter(Boolean).join(" ")
    : classWords(role.class);
  return detail && detail !== kind ? `${kind} · ${detail}` : kind;
}

/** What the scan thinks it is for: "App · shop 1.4.2", "Database · PostgreSQL 16". */
export function roleWords(role: Role): string {
  const what = classWords(role.class);
  const product = productWords(role);
  const detail = product ? [product, text(role.version)].filter(Boolean).join(" ") : "";
  return detail && detail.toLowerCase() !== what.toLowerCase() ? `${what} · ${detail}` : what;
}

/** An item's role when the API gave one of the right shape. */
export function roleOf(item: Pick<Item, "role">): Role | null {
  const role = item.role;
  return role !== null && typeof role === "object" && !Array.isArray(role) ? role : null;
}

function classWords(value: unknown): string {
  return lookup(CLASS_WORDS, value) ?? text(value);
}

function productWords(role: Role): string {
  const product = role.product;
  if (product === null || product === undefined || product === "") return "";
  return lookup(PRODUCT_WORDS, product) ?? text(product);
}

/** A kind's title from the registry, or the kind as it came. */
export function kindTitle(kind: unknown, kinds: Kind[]): string {
  return (
    kinds.find((k) => k.id === kind)?.title ?? (kind === "cloud.snapshot" ? "Snapshot" : text(kind))
  );
}

/** The groups of the Found page, in their order. */
export const GROUPS = [
  { id: "apps", title: "Apps" },
  { id: "data", title: "Databases and caches" },
  { id: "sites", title: "Sites" },
  { id: "schedules", title: "Schedules" },
  { id: "ports", title: "Open ports" },
  // An account's places (spec 081 §7.2): what a provider holds, by what it is.
  { id: "machines", title: "Servers and machines" },
  { id: "account-data", title: "Data" },
  { id: "network", title: "Network" },
  { id: "zones", title: "Zones" },
  { id: "projects", title: "Projects" },
  { id: "other", title: "Everything else" },
  { id: "managed", title: "Already managed by Ever One" },
] as const;

export type GroupId = (typeof GROUPS)[number]["id"];

const RUNNABLE = new Set(["container", "unit", "process"]);

/** The group of each kind an account lists (`cloud.*`, `dns.*`, `app.*`). */
const ACCOUNT_GROUPS: Record<string, GroupId> = {
  "cloud.server": "machines",
  "cloud.cluster": "machines",
  "cloud.database": "account-data",
  "cloud.volume": "account-data",
  "cloud.snapshot": "account-data",
  "cloud.bucket": "account-data",
  "cloud.address": "network",
  "cloud.firewall": "network",
  "cloud.balancer": "network",
  "dns.zone": "zones",
  "app.project": "projects",
};

/**
 * The group of an item among `all` (its place's items). Things One made go under "Already
 * managed"; a database or cache that a `database` item stands for is "Everything else" (the
 * database item is the one listed with the databases), one that nothing stands for is listed
 * with them itself. A runnable thing without a role is an app unless it came from a package, as
 * the scan's own role rules say.
 */
export function groupOf(item: Item, owned: ReadonlySet<string>): GroupId {
  if (item.managed === true) return "managed";
  if (Object.hasOwn(ACCOUNT_GROUPS, item.kind)) return ACCOUNT_GROUPS[item.kind] as GroupId;
  switch (item.kind) {
    case "stack":
      return "apps";
    case "database":
      return "data";
    case "site":
      return "sites";
    case "schedule":
      return "schedules";
    case "listener":
      return "ports";
  }
  if (!RUNNABLE.has(item.kind)) return "other";
  const role = roleOf(item)?.class;
  if (role === "app") return "apps";
  if (role === "database" || role === "cache") return owned.has(item.key) ? "other" : "data";
  if (!role) return attrsOf(item).origin === "package" ? "other" : "apps";
  return "other";
}

/** The keys that a `database` item says it is run by: what the database items stand for. */
export function ownedByDatabases(items: Item[]): Set<string> {
  const owned = new Set<string>();
  for (const item of items) {
    if (item.kind !== "database") continue;
    for (const link of linksList(item)) if (link.rel === "owned_by") owned.add(link.to);
  }
  return owned;
}

/**
 * The items by group, in the page's order; groups without items are left out. One pass over the
 * items and their links: a place of 5,000 items groups in a few milliseconds.
 */
export function grouped(items: Item[]): { id: GroupId; title: string; items: Item[] }[] {
  const owned = ownedByDatabases(items);
  const by = new Map<GroupId, Item[]>();
  for (const item of items) {
    let id: GroupId;
    try {
      id = groupOf(item, owned);
    } catch {
      // An item of a shape no rule expects is still listed.
      id = "other";
    }
    const bucket = by.get(id);
    if (bucket) bucket.push(item);
    else by.set(id, [item]);
  }
  return GROUPS.flatMap((g) => {
    const list = by.get(g.id) ?? [];
    return list.length > 0 ? [{ id: g.id, title: g.title, items: list }] : [];
  });
}

/** Whether a person can tick the item to adopt it. */
export function adoptable(item: Item, kinds: Kind[]): boolean {
  if (item.kind === "cloud.snapshot") return false;
  if (item.managed || item.gone_at || item.adopted || neverAdopted(item)) return false;
  return kinds.find((k) => k.id === item.kind)?.adoptable === true;
}

/** Why the item may never be adopted, in the words of the predicate the plan applies; `""` when it may be. */
export function neverAdopted(item: Pick<Item, "refusal">): string {
  return item.refusal ? text(item.refusal.detail) || text(item.refusal.reason) : "";
}

// ── Facts ───────────────────────────────────────────────────────────────────

/** How a fact is called on screen. */
const FACT_WORDS: Record<string, string> = {
  image: "Image",
  image_id: "Image id",
  restart: "Restart policy",
  env: "Variables",
  ports: "Published ports",
  exposed: "Exposed ports",
  mounts: "Mounts",
  networks: "Networks",
  health: "Health check",
  command: "Command",
  exec: "Command",
  user: "Runs as",
  origin: "Origin",
  working_dir: "Folder",
  services: "Services",
  names: "Names",
  upstream: "Upstream",
  upstreams: "Upstreams",
  proxy: "Served by",
  not_after: "Valid until",
  issuer: "Issuer",
  renewal: "Renewed by",
  when: "When",
  manager: "Kept running by",
  driver: "Driver",
  mountpoint: "Mount point",
  subnet: "Subnet",
  protocol: "Protocol",
  address: "Address",
  port: "Port",
  scope: "Listens on",
  exposure: "Reachable from",
  engine: "Engine",
  version: "Version",
  compose_service: "Compose service",
  compose: "Compose",
  created: "Created",
  labels: "Labels",
  id: "Id",
  program: "Program",
  runs_as: "Runs as a",
  class: "Class",
  data: "Data in",
  also_at: "Also at",
  enabled: "Starts at boot",
  degraded: "Degraded",
  files: "Files",
};

/** The facts the panel does not list as facts (they are said elsewhere). */
const NOT_FACTS = new Set(["owner_guessed"]);

/** A fact's name for people. */
export function factLabel(name: unknown): string {
  const known = lookup(FACT_WORDS, name);
  if (known) return known;
  const words = text(name)
    .replace(/[_.-]+/g, " ")
    .trim();
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** Where a port listens (a listener's `scope`): an address, never a claim of who can reach it. */
const SCOPE_WORDS: Record<string, string> = {
  any: "every address",
  public: "a public address",
  private: "a private address",
  local: "this machine only",
  loopback: "this machine only",
  internal: "inside its network only",
};

/**
 * Who can reach a port (the `exposure` verdict, spec 080). `unknown` is a bind beyond the machine
 * that nothing checked against a firewall. The older words (`loopback`, `internal`) read a database
 * from before the verdict. Before it, a database's `public` meant a wildcard bind nothing checked,
 * so an agent not yet upgraded reads "anywhere" until it is.
 */
const EXPOSURE_WORDS: Record<string, string> = {
  local: "this machine only",
  private: "inside its network only",
  filtered: "nobody: a firewall drops it",
  restricted: "some addresses only",
  unknown: "not checked",
  public: "anywhere",
  loopback: "this machine only",
  internal: "inside its network only",
};

/** One published port: `8080→80`, `127.0.0.1:8080→8080`, with `/udp` for UDP. */
export function portWords(port: unknown): string {
  if (port === null || typeof port !== "object" || Array.isArray(port)) return text(port);
  const p = port as { host?: unknown; host_ip?: unknown; container?: unknown; proto?: unknown };
  const ip = typeof p.host_ip === "string" ? text(p.host_ip) : "";
  const wide = ip === "" || ip === "0.0.0.0" || ip === "::" || ip === "*";
  const host = text(p.host);
  const left = !wide && host && !host.includes(":") ? `${ip}:${host}` : host;
  const right = text(p.container);
  const proto = p.proto === "udp" ? "/udp" : "";
  return left && right ? `${left}→${right}${proto}` : `${left || right}${proto}`;
}

/** A variable as the scan reports it: a name, and whether the name looks like a secret. */
export interface Variable {
  name: string;
  secret: boolean;
}

/** The names of an `env` fact; a value is never read, whatever the shape. */
export function variables(value: unknown): Variable[] {
  return list(value).flatMap((entry) => {
    if (typeof entry === "string") {
      // A bare `NAME=value` from an older sender: keep the name only.
      const name = text(entry.split("=")[0]).trim();
      return name ? [{ name, secret: false }] : [];
    }
    const v = record(entry);
    if (typeof v.name === "string" && text(v.name).trim()) {
      return [{ name: text(v.name), secret: v.secret === true }];
    }
    return [];
  });
}

/** A mount: `shop_pgdata → /var/lib/postgresql/data`, read-only said. */
function mountWords(mount: Record<string, unknown>): string {
  const source = text(mount.source) || text(mount.type);
  const ro = mount.rw === false ? " (read only)" : "";
  return `${source} → ${text(mount.target)}${ro}`;
}

/**
 * Any fact value as one short line of text. Lists are joined, objects become `key: value`; a list
 * fact that came as a single value reads as that value.
 */
export function valueWords(name: string, value: unknown): string {
  if (value === null || value === undefined) return "";
  if (name === "ports") return listOf(value).map(portWords).filter(Boolean).join(", ");
  if (name === "env") {
    return Array.isArray(value)
      ? variables(value)
          .map((v) => v.name)
          .join(", ")
      : // Never a variable's value: a sender that sent text here gets nothing shown.
        "";
  }
  if (name === "scope") return lookup(SCOPE_WORDS, value) ?? text(value);
  if (name === "exposure") return lookup(EXPOSURE_WORDS, value) ?? text(value);
  if (name === "mounts") {
    return listOf(value)
      .map((m) => (isRecord(m) ? mountWords(m) : text(m)))
      .join(", ");
  }
  if (typeof value === "boolean") return value ? "Yes" : "No";
  if ((name === "not_after" || name === "created") && typeof value === "string") {
    // The day is what a person reads of a validity or a creation date.
    return /^\d{4}-\d{2}-\d{2}T/.test(value) ? value.slice(0, 10) : text(value);
  }
  if (Array.isArray(value)) {
    return value.map((v) => (isRecord(v) ? objectWords(v) : text(v))).join(", ");
  }
  if (isRecord(value)) return objectWords(value);
  return text(value);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function listOf(value: unknown): unknown[] {
  return Array.isArray(value) ? value : [value];
}

function objectWords(value: Record<string, unknown>): string {
  return text(
    Object.entries(value)
      .filter(([, v]) => v !== null && v !== undefined && v !== "")
      .map(([k, v]) => `${text(k)}: ${text(v)}`)
      .join(", "),
  );
}

export const SNAPSHOT_BILLING =
  "Snapshots are read-only here. Your provider’s storage prices and retention rules apply.";

/** Require a full timestamp with its offset. Date.parse alone accepts local times and rolls invalid days forward. */
function snapshotDate(value: unknown): string {
  if (
    typeof value !== "string" ||
    value.length > 40 ||
    !/^\d{4}-\d{2}-\d{2}T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/i.test(
      value,
    ) ||
    !Number.isFinite(Date.parse(value))
  )
    return "";
  const day = value.slice(0, 10);
  return new Date(day).toISOString().slice(0, 10) === day ? new Date(value).toLocaleString() : "";
}

/** Only display known metadata. A disk requirement is separate from the size of the snapshot. */
function snapshotFacts(attrs: Record<string, unknown>) {
  const word = (value: unknown) =>
    typeof value === "string" && /^[A-Za-z0-9_-]{1,64}$/.test(value) ? value : "";
  const size = (n: unknown, unit: string) =>
    typeof n === "number" && n >= 0 && n <= Number.MAX_SAFE_INTEGER ? `${n} ${unit}` : "";
  const source =
    attrs.source_kind === "cloud.server"
      ? "Server"
      : attrs.source_kind === "cloud.volume"
        ? "Volume"
        : "";
  const region = word(attrs.region);
  const regions = list(attrs.regions);
  const rows: [string, string, string][] = [
    ["source_kind", "Source", source],
    ["source_id", "Source ID", word(attrs.source_id)],
    ["status", "Status", word(attrs.status)],
    ["region", "Region", region],
    [
      "regions",
      "Regions",
      !region && regions.length <= 64 && regions.every(word) ? regions.join(", ") : "",
    ],
    ["size_gb", "Size", size(attrs.size_gb, "GB")],
    ["size_gib", "Size", size(attrs.size_gib, "GiB")],
    [
      "size_bytes",
      "Size",
      Number.isSafeInteger(attrs.size_bytes) ? size(attrs.size_bytes, "bytes") : "",
    ],
    [
      "min_disk_gb",
      "Minimum disk",
      Number.isSafeInteger(attrs.min_disk_gb) ? size(attrs.min_disk_gb, "GB") : "",
    ],
    ["arch", "Architecture", word(attrs.arch)],
    ["created_at", "Created", snapshotDate(attrs.created_at)],
    ["expires_at", "Expires", snapshotDate(attrs.expires_at)],
  ];
  return rows
    .filter(([, , value]) => value)
    .map(([name, label, value]) => ({ name, label, value }));
}

/** The kind's summary facts that have a value, at most two: `[label, text]`. */
export function summaryFacts(item: Item, kinds: Kind[]): [string, string][] {
  const names = list(kinds.find((k) => k.id === item.kind)?.summary);
  const attrs = attrsOf(item);
  if (item.kind === "cloud.snapshot") {
    const facts = snapshotFacts(attrs);
    // Keep the provider's summary order and fill gaps for scans from older registries.
    const preferred = new Set([...names, ...facts.map((f) => f.name)]);
    const summary: [string, string][] = [];
    for (const name of preferred) {
      const row = facts.find((f) => f.name === name);
      if (row) summary.push([row.label, row.value]);
      if (summary.length === 2) break;
    }
    return summary;
  }
  const out: [string, string][] = [];
  for (const name of names) {
    if (typeof name !== "string") continue;
    // A listener's reach is `scope` from a real scan and `exposure` from older fixtures.
    const fact = name === "scope" && !Object.hasOwn(attrs, "scope") ? "exposure" : name;
    const words = Object.hasOwn(attrs, fact) ? valueWords(fact, attrs[fact]) : "";
    if (words) out.push([factLabel(fact), words]);
    if (out.length === 2) break;
  }
  return out;
}

/** Every fact of an item, in a stable order, as rows the panel lists. */
export function factRows(item: Item): { name: string; label: string; value: unknown }[] {
  const attrs = attrsOf(item);
  if (item.kind === "cloud.snapshot") return snapshotFacts(attrs);
  return Object.keys(attrs)
    .filter((name) => !NOT_FACTS.has(name))
    .sort((a, b) => factLabel(a).localeCompare(factLabel(b)))
    .map((name) => ({ name, label: factLabel(name), value: attrs[name] }));
}

/** The owner of an open port was inferred (its process was not visible), not read. */
export function ownerGuessed(item: Item): boolean {
  return attrsOf(item).owner_guessed === true;
}

// ── Links ───────────────────────────────────────────────────────────────────

/** How one item relates to another, read from the first to the second. */
const REL_WORDS: Record<string, { out: string; in: string }> = {
  part_of: { out: "Part of", in: "Holds" },
  owned_by: { out: "Run by", in: "Runs" },
  routes_to: { out: "Sends traffic to", in: "Gets traffic from" },
  secured_by: { out: "Secured by", in: "Secures" },
  mounts: { out: "Mounts", in: "Mounted by" },
  joins: { out: "Joins", in: "Joined by" },
  starts: { out: "Starts", in: "Started by" },
  served_by: { out: "Served by", in: "Serves" },
};

export function relWords(rel: unknown, direction: "out" | "in"): string {
  const words = lookup(REL_WORDS, rel);
  return words ? words[direction] : text(rel).replace(/_/g, " ");
}

/**
 * An item's links both ways: what it points at, and what points at it. A link to itself is left
 * out; a link to a key the place does not list has no target (it shows as the key).
 */
export function linksOf(
  item: Item,
  all: Item[],
): { rel: string; direction: "out" | "in"; key: string; target: Item | undefined }[] {
  const byKey = new Map(all.map((i) => [i.key, i]));
  const out = linksList(item)
    .filter((link) => link.to !== item.key)
    .map((link) => ({
      rel: link.rel,
      direction: "out" as const,
      key: link.to,
      target: byKey.get(link.to),
    }));
  const incoming = all.flatMap((other) =>
    other.key === item.key
      ? []
      : linksList(other)
          .filter((link) => link.to === item.key)
          .map((link) => ({
            rel: link.rel,
            direction: "in" as const,
            key: other.key,
            target: other,
          })),
  );
  return [...out, ...incoming];
}

/**
 * An item's history entry in words. A `noted` (a note new on the item, or a certificate's next
 * step towards its end) names its notes with `noteLabel`, the notes dictionary's badge
 * (`notes.ts`); without one, each code shows as itself.
 */
export function eventWords(event: ItemEvent, noteLabel: (code: string) => string = text): string {
  switch (event.kind) {
    case "found":
      return event.first_scan ? "Found like this at the first look" : "Found";
    case "changed": {
      const changed = list(event.changed).map(factLabel).filter(Boolean);
      return changed.length > 0 ? `Changed: ${changed.join(", ")}` : "Changed";
    }
    case "gone":
      return "Gone: two scans in a row did not find it";
    case "back":
      return "Back after being gone";
    case "noted": {
      const noted = list(event.changed)
        .map((code) => text(noteLabel(text(code))))
        .filter(Boolean);
      return noted.length > 0 ? `Noted: ${noted.join(", ")}` : "Noted";
    }
    default:
      return text(event.kind);
  }
}

// ── Plans ───────────────────────────────────────────────────────────────────

/** What an adopted thing can be asked to do, as people say it. */
export const VERB_WORDS: Record<string, string> = {
  status: "status",
  logs: "logs",
  start: "start",
  stop: "stop",
  restart: "restart",
  reload: "reload",
  exec: "run a command",
  backup: "back up",
};

export function verbWords(verbs: unknown): string {
  return list(verbs)
    .map((v) => lookup(VERB_WORDS, v) ?? text(v))
    .join(", ");
}

/** Why a verb the kind has will not be offered here. */
export function missingWords(why: unknown, manager?: string): string {
  switch (why) {
    case "observe_only": {
      const by = text(manager);
      return by && by !== "unknown"
        ? `it is kept running by ${by}, which Ever One can watch but not drive`
        : "it was started by hand or by something Ever One can watch but not drive";
    }
    case "source_cannot":
      return "this place cannot do that yet";
    case "not_offered":
      return "this place does not offer it now";
    case "source_unavailable":
      return "the plugin for this kind of place is off";
    default:
      return text(why).replace(/_/g, " ");
  }
}

/**
 * What the plan says an item will answer to: "Status only" when only `status` is left because of
 * how it is kept running, else the verbs; with the verbs it will not answer to, grouped by why.
 */
export function answersTo(
  entry: Pick<PlanEntry, "verbs" | "missing"> & { notes?: string[] },
  manager?: string,
): {
  line: string;
  observeOnly: boolean;
  /** Why it answers to its status only, when it does. */
  reason: string | null;
  missing: { why: string; verbs: string }[];
} {
  // Observe-only shows in the verbs the plan leaves out, or (for a kind whose only verb is its
  // status, a process) in the note the scan put on it.
  const verbs = list(entry.verbs);
  const missingList = list(entry.missing).map(record);
  const observeOnly =
    verbs.length <= 1 &&
    (missingList.some((m) => m.why === "observe_only") ||
      list(entry.notes).includes("manager.observe_only"));
  const line =
    verbs.length === 0
      ? "Nothing yet"
      : observeOnly
        ? "Status only"
        : verbWords(verbs).replace(/^./, (c) => c.toUpperCase());
  // Grouped by the words a person reads: a verb its place does not offer now says, in the place's
  // own words, what would allow it.
  const byWhy = new Map<string, unknown[]>();
  for (const m of missingList) {
    const detail = m.why === "not_offered" ? text(m.detail).replace(/\.$/, "") : "";
    const why = detail || missingWords(text(m.why), manager);
    const bucket = byWhy.get(why);
    if (bucket) bucket.push(m.verb);
    else byWhy.set(why, [m.verb]);
  }
  const missing = [...byWhy.entries()].map(([why, verbs]) => ({
    why,
    verbs: verbWords(verbs),
  }));
  const reason = observeOnly ? missingWords("observe_only", manager) : null;
  return { line, observeOnly, reason, missing };
}

/**
 * Why an item cannot be adopted, in words: the plan's own (`detail`) when it gives them, as for
 * what may never be adopted (the predicate's reasons are worded once, by the server).
 */
export function refusalWords(reason: unknown, kind?: Kind, detail?: unknown): string {
  const given = text(detail);
  if (given) return given;
  switch (reason) {
    case "item_gone":
      return "It is gone from the place.";
    case "managed_by_ever_one":
      return "Ever One made it and manages it already.";
    case "kind_unknown":
      return "Ever One does not know this kind of thing yet, so it can only be watched.";
    case "not_adoptable":
      return `${kind?.plural ?? "Things of this kind"} describe other things and are not adopted on their own.`;
    case "already_adopted":
      return "It is adopted already.";
    default:
      return text(reason).replace(/_/g, " ");
  }
}

/** What an adopted thing's place does not carry out now, grouped by why. */
export function notOfferedNow(adoption: Pick<Adoption, "not_offered">): {
  verbs: string;
  why: string;
}[] {
  const byWhy = new Map<string, unknown[]>();
  for (const one of list(adoption.not_offered).map(record)) {
    const why = text(one.why);
    const bucket = byWhy.get(why);
    if (bucket) bucket.push(one.verb);
    else byWhy.set(why, [one.verb]);
  }
  return [...byWhy.entries()].map(([why, verbs]) => ({ why, verbs: verbWords(verbs) }));
}

/** A name a person gives an adopted thing: 1 to 200 printable characters. */
export function validName(name: string): string | null {
  const trimmed = name.trim();
  if (!trimmed) return "Give it a name.";
  if ([...name].length > 200) return "At most 200 characters.";
  // biome-ignore lint/suspicious/noControlCharactersInRegex: control characters are what it refuses
  if (/[\u0000-\u001f\u007f]/.test(name)) return "Only printable characters.";
  return null;
}

/** The project adopted things go to when the person picks none (spec 080 decision 22). */
export const DEFAULT_PROJECT = "Imported";
/** Their environment when the person picks none. */
export const DEFAULT_ENVIRONMENT = "production";
/** The environments every project has (the default ones while "Imported" does not exist yet). */
export const BUILT_IN_ENVIRONMENTS = ["production", "preview", "development"];

/** Where adopted things go: a project's slug (`""`: Imported) and an environment's name. */
export interface Where {
  project: string;
  environment: string;
}

/**
 * The body of `POST /v1/discovery/adoptions` for a plan the person saw: the planned items only
 * (a refused one would refuse the whole request), the plan's digest, the names changed, and
 * where they go when that is not the default.
 */
export function adoptBody(
  plan: Plan,
  names: Record<string, string>,
  where?: Where,
): {
  items: string[];
  digest: string;
  names?: Record<string, string>;
  project?: string;
  environment?: string;
} {
  const items = plan.plans.map((p) => p.item_id);
  const changed: Record<string, string> = {};
  for (const p of plan.plans) {
    const name = names[p.item_id]?.trim();
    if (name && name !== p.name) changed[p.item_id] = name;
  }
  const body: ReturnType<typeof adoptBody> = { items, digest: plan.digest };
  if (Object.keys(changed).length > 0) body.names = changed;
  const project = where?.project.trim();
  const environment = where?.environment.trim();
  if (project) body.project = project;
  if (environment && environment !== DEFAULT_ENVIRONMENT) body.environment = environment;
  return body;
}

/** What an adoption covers: "Stack, with 3 containers", "Service". */
export function adoptionWhat(key: unknown, includes: unknown, kinds: Kind[]): string {
  const title = (id: string) => kinds.find((k) => k.id === id);
  const own = title(kindOfKey(key))?.title ?? kindOfKey(key);
  const keys = list(includes);
  if (keys.length === 0) return own;
  const counts = new Map<string, number>();
  for (const k of keys) counts.set(kindOfKey(k), (counts.get(kindOfKey(k)) ?? 0) + 1);
  const parts = [...counts.entries()].map(([id, n]) => {
    const kind = title(id);
    const word = n === 1 ? (kind?.title ?? id) : (kind?.plural ?? id);
    return `${n} ${word.toLowerCase()}`;
  });
  return `${own}, with ${parts.join(", ")}`;
}

/** The kind id of an item key (`<kind>:<native name>`; a kind id holds no colon). */
export function kindOfKey(key: unknown): string {
  const words = text(key);
  const at = words.indexOf(":");
  return at > 0 ? words.slice(0, at) : words;
}
