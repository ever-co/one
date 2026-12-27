/**
 * The compute page's pure rules: the API shapes, runner and server labels, server names, the
 * add-server form and why a request was refused. No Solid, no DOM — `node --test` runs
 * `model.test.mjs` against this file as it is (Node strips the type annotations).
 *
 * Money is integer cents ("minor"), as the API sends it; it becomes dollars only on screen.
 */

// ── the API ─────────────────────────────────────────────────────────────────

export type ServerKind = "byo" | "managed" | "cloud";
export type ServerStatus = "pending" | "online" | "offline";

/** What a server's agent says about its machine; older agents say less. */
export interface ServerInfo {
  version?: string;
  os?: string;
  arch?: string;
  cpus?: number;
  memory_mib?: number;
  hostname?: string;
}

/** `GET /v1/compute/servers`, oldest first. */
export interface Server {
  id: string;
  /** The runner id that selects it: `byo:<id>`. */
  runner: string;
  name: string;
  kind: ServerKind | string;
  provider: string | null;
  /** The machine's id at `provider`, for a machine in the team's own account (adopted, cloud). */
  provider_ref?: string | null;
  size: string | null;
  region: string | null;
  ipv4: string | null;
  info: ServerInfo | null;
  /** `online` while its agent was heard from in the last 90 s: time-based, so re-fetch. */
  status: ServerStatus | string;
  created_at: string;
  last_seen_at: string | null;
  /** What the node agent reported about its host (spec 025); absent from older agents. */
  facts?: Facts | null;
  /** The agent's link to Ever One: how it is connected, since when, and its version. */
  link?: Link | null;
}

/** A server's link (spec 025): `ws`, `long-poll`, or `offline`. */
export interface Link {
  mode: "ws" | "long-poll" | "offline" | string;
  since: string | null;
  agent_version?: string | null;
}

/** The node agent's facts about its host (`ever-one-node-proto` `Facts`); every field optional. */
export interface Facts {
  hostname?: string;
  os?: string;
  arch?: string;
  kernel?: string;
  distribution?: { id?: string; version?: string; name?: string; like?: string[] };
  cgroup?: string;
  systemd?: boolean;
  engine?: { name?: string; version?: string; api_version?: string; rootless?: boolean };
  cpu_model?: string;
  cpus?: number;
  memory_mib?: number;
  disks?: { mount: string; fs?: string; size_mib: number; free_mib: number }[];
  addresses?: {
    public_v4?: string[];
    public_v6?: string[];
    private_v4?: string[];
    private_v6?: string[];
  };
  gpu?: boolean;
  gpus?: string[];
  virtualization?: string;
  provider_hint?: string;
  region_hint?: string;
}

/** The commands that start a server's agent with its token. */
export interface Install {
  docker: string;
  binary: string;
}

/** `POST /v1/compute/servers` (201) and `POST /v1/compute/servers/<id>/token`: shown once. */
export interface ServerToken {
  id?: string;
  runner?: string;
  token: string;
  install: Install;
}

export interface Size {
  key: string;
  name: string;
  millicpu: number;
  memory_mib: number;
  /** Per month, in cents. */
  monthly_minor: number;
  slug: string;
}

export interface Region {
  key: string;
  name: string;
}

/** `GET /v1/compute/clouds`: every cloud provider this installation has. */
export interface Cloud {
  id: string;
  name: string;
  /** The installation offers managed servers in it, on its own account. */
  managed: boolean;
  /** The team connected its own account. */
  connected: boolean;
  sizes: Size[];
  regions: Region[];
}

/** One entry of the runner or sandbox picker (`GET /v1/compute`). */
export interface PickerOption {
  id: string;
  provisioned: boolean;
}

/** `table[key]`, own entries only: a server string like "constructor" is not a label. */
function lookup<T>(table: Record<string, T>, key: unknown): T | undefined {
  return typeof key === "string" && Object.hasOwn(table, key) ? table[key] : undefined;
}

export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

/** A tone of this model in the console's status vocabulary (`StatusChip`): `primary` reads as `info`. */
export function statusTone(tone: Tone): "neutral" | "info" | "success" | "warning" | "danger" {
  return tone === "primary" ? "info" : tone;
}

// ── servers ─────────────────────────────────────────────────────────────────

const STATUS: Record<string, { label: string; short: string; tone: Tone }> = {
  online: { label: "Online", short: "online", tone: "success" },
  offline: { label: "Offline", short: "offline", tone: "neutral" },
  pending: { label: "Waiting for its agent", short: "not connected yet", tone: "warning" },
};

/** A server's status: `Online`, `Offline`, or `Waiting for its agent` before it first connects. */
export function statusView(status: unknown): { label: string; short: string; tone: Tone } {
  const known = lookup(STATUS, status);
  if (known) return known;
  const text = typeof status === "string" && status ? status : "unknown";
  return { label: text.charAt(0).toUpperCase() + text.slice(1), short: text, tone: "neutral" };
}

const KIND: Record<ServerKind, { label: string; title: string; description: string; tone: Tone }> =
  {
    byo: {
      label: "BYO",
      title: "Your machine",
      description: "Any machine you run. Install the agent on it with one command.",
      tone: "neutral",
    },
    managed: {
      label: "Managed",
      title: "Managed",
      description: "Created for you on this installation's cloud account, metered by size.",
      tone: "info",
    },
    cloud: {
      label: "Your cloud",
      title: "In your cloud",
      description: "Created in your connected cloud account, which bills you for the machine.",
      tone: "primary",
    },
  };

// ── what Ever charges for your own machines (spec 013) ─────────────────────

/**
 * The BYO time rates billing publishes (`GET /v1/billing`'s `rates`). `null` when billing is
 * absent (a self-hosted installation): then no fee is mentioned at all.
 */
export interface ByoRates {
  byo_server_month_minor: number;
  node_month_minor: number;
  cluster_minimum_minor: number;
}

/** Cents as whole dollars when they are whole: `$3`, `$10`, `$2.50`. */
function fee(minor: number): string {
  return (minor % 100 === 0 ? WHOLE : CENTS).format(minor / 100);
}

/** What a BYO server costs: `$3 per server per month while it's online.` */
export function byoFee(rates: ByoRates | null | undefined): string {
  return rates
    ? `${fee(rates.byo_server_month_minor)} per server per month while it's online.`
    : "";
}

/** What a connected cloud's nodes cost Ever-side (the cloud bills the machines itself). */
export function cloudFee(rates: ByoRates | null | undefined): string {
  return rates
    ? `Ever adds ${fee(rates.node_month_minor)} per node per month, billed by the hour (minimum ${fee(rates.cluster_minimum_minor)} per connected cloud each month).`
    : "";
}

/** The Clouds section's explanation, with the time charge when billing is on. */
export function cloudsDescription(rates: ByoRates | null | undefined): string {
  const fees = rates
    ? ` You pay your cloud directly; Ever adds only a time charge of ${fee(rates.node_month_minor)} per node per month, billed by the hour, with a ${fee(rates.cluster_minimum_minor)} minimum per connected cloud each month. No percentage fees.`
    : "";
  return `Connect your own cloud account to create servers in it.${fees} Its API token is stored sealed and never shown again.`;
}

/** What connecting a cloud starts (the per-cluster minimum), when billing is on. */
export function connectNote(
  cloud: Pick<Cloud, "name">,
  rates: ByoRates | null | undefined,
): string {
  return rates
    ? `Connecting ${cloud.name} starts its ${fee(rates.cluster_minimum_minor)} monthly minimum for as long as it stays connected.`
    : "";
}

/** A kind of server: its badge and how the add dialog explains it (with its fee, given rates). */
export function kindView(
  kind: unknown,
  rates?: ByoRates | null,
): {
  label: string;
  title: string;
  description: string;
  tone: Tone;
} {
  const known = lookup(KIND, kind);
  if (known) {
    const extra = kind === "byo" ? byoFee(rates) : kind === "cloud" ? cloudFee(rates) : "";
    return extra ? { ...known, description: `${known.description} ${extra}` } : known;
  }
  const text = typeof kind === "string" && kind ? kind : "Server";
  return { label: text, title: text, description: "", tone: "neutral" };
}

export const NAME_MAX = 63;

/** What a person types, as a server name: lower case, with hyphens for spaces and underscores. */
export function asServerName(typed: string): string {
  return typed.toLowerCase().replace(/[\s_]+/g, "-");
}

/** What is wrong with a server name, or `null`. The server checks the same. */
export function serverNameError(raw: string): string | null {
  const name = raw.trim();
  if (!name) return "Enter a name for the server.";
  if (name.length > NAME_MAX) return `Up to ${NAME_MAX} characters.`;
  if (!/^[a-z0-9-]+$/.test(name)) return "Use lowercase letters, digits and hyphens only.";
  if (name.startsWith("-") || name.endsWith("-")) return "Start and end with a letter or digit.";
  return null;
}

const decimal = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });
const oneDecimal = new Intl.NumberFormat("en-US", { maximumFractionDigits: 1 });

const positive = (n: unknown): n is number => typeof n === "number" && Number.isFinite(n) && n > 0;
const text = (s: unknown): s is string => typeof s === "string" && s.trim() !== "";

/** Millicores as vCPUs: `0.25 vCPU`, `1 vCPU`, `8 vCPUs`. */
export function vcpus(millicpu: number): string {
  const n = millicpu / 1000;
  return `${decimal.format(n)} ${n > 1 ? "vCPUs" : "vCPU"}`;
}

/** MiB as people read memory: `512 MB`, `1 GB`, `1.5 GB`. */
export function memory(mib: number): string {
  if (mib < 1024) return `${Math.round(mib)} MB`;
  return `${oneDecimal.format(mib / 1024)} GB`;
}

/** What the agent reported: `linux/amd64 · 8 CPUs · 16 GB · agent 0.3.1`; empty before it does. */
export function machine(info: ServerInfo | null | undefined): string {
  if (!info || typeof info !== "object") return "";
  const parts: string[] = [];
  const platform = [info.os, info.arch].filter(text).join("/");
  if (platform) parts.push(platform);
  if (positive(info.cpus)) parts.push(`${info.cpus} ${info.cpus === 1 ? "CPU" : "CPUs"}`);
  if (positive(info.memory_mib)) parts.push(memory(info.memory_mib));
  if (text(info.version)) parts.push(`agent ${info.version.replace(/^v/, "")}`);
  return parts.join(" · ");
}

/** The machine's own name, when its agent said it. */
export function hostname(info: ServerInfo | null | undefined): string | null {
  return info && typeof info === "object" && text(info.hostname) ? info.hostname : null;
}

/** Where a managed or cloud server lives: `DigitalOcean · Small · New York`; empty for BYO. */
export function placement(
  server: Pick<Server, "provider" | "size" | "region">,
  clouds: readonly Cloud[] = [],
): string {
  if (!server.provider) return "";
  const cloud = clouds.find((c) => c.id === server.provider);
  const parts = [cloud?.name ?? server.provider];
  if (server.size) parts.push(cloud?.sizes.find((s) => s.key === server.size)?.name ?? server.size);
  if (server.region) {
    parts.push(cloud?.regions.find((r) => r.key === server.region)?.name ?? server.region);
  }
  return parts.join(" · ");
}

/** The machine at its provider: `DigitalOcean · 4242`; empty when the view names no machine. */
export function atProvider(
  server: Pick<Server, "provider" | "provider_ref">,
  clouds: readonly Cloud[] = [],
): string {
  if (!server.provider || !server.provider_ref) return "";
  const cloud = clouds.find((c) => c.id === server.provider);
  return `${cloud?.name ?? server.provider} · ${server.provider_ref}`;
}

/** When the agent was last heard from: `just now`, `5 min ago`, `3 h ago`, `2 days ago`. */
export function seen(iso: string | null | undefined, now = Date.now()): string {
  if (!iso) return "Never";
  const at = new Date(iso).getTime();
  if (Number.isNaN(at)) return "—";
  const seconds = Math.max(0, Math.round((now - at) / 1000));
  if (seconds < 45) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours} h ago`;
  const days = Math.round(hours / 24);
  return `${days} ${days === 1 ? "day" : "days"} ago`;
}

/** What removing a server does, for its confirmation. */
export function removeNote(
  server: Pick<Server, "kind" | "provider">,
  options: { cloudName?: string; teamRunner?: boolean } = {},
): string {
  const parts = ["Jobs running on it end now, and its agent can no longer connect."];
  if (server.provider && (server.kind === "managed" || server.kind === "cloud")) {
    parts.push(`The server is deleted from ${options.cloudName ?? server.provider} too.`);
  }
  parts.push(
    options.teamRunner
      ? "It is the team's runner: pick another one, or new work can't start."
      : "A project that runs on it needs another runner.",
  );
  return parts.join(" ");
}

// ── runners ─────────────────────────────────────────────────────────────────

/** The runner-id prefix that names one of the team's servers. */
export const SERVER_PREFIX = "byo:";

export function isServerRunner(id: unknown): id is string {
  return typeof id === "string" && id.startsWith(SERVER_PREFIX);
}

const LABEL: Record<string, string> = {
  local: "Local",
  docker: "Docker",
  k8s: "Kubernetes",
  triggerdev: "Trigger.dev",
  rivet: "Rivet",
  temporal: "Temporal",
  "node:vm": "Node vm",
  "quickjs-wasm": "QuickJS (WebAssembly)",
  ses: "SES",
  "isolated-vm": "isolated-vm",
  agentos: "AgentOS",
  "vercel-sandbox": "Vercel Sandbox",
  e2b: "E2B",
};

type Named = Pick<Server, "runner" | "name">;
type Watched = Pick<Server, "runner" | "name" | "status">;

/** A runner or sandbox by name; one of the team's servers by its own name. */
export function label(id: string, servers: readonly Named[] = []): string {
  if (isServerRunner(id)) {
    const server = servers.find((s) => s.runner === id);
    return server ? server.name : `Server ${id.slice(SERVER_PREFIX.length)}`;
  }
  return lookup(LABEL, id) ?? id;
}

/** The picker's runner ids, split: the platform's runners, then the team's servers. */
export function partitionRunners(options: readonly PickerOption[]): {
  builtIn: string[];
  servers: string[];
} {
  const builtIn: string[] = [];
  const servers: string[] = [];
  for (const o of options) (isServerRunner(o.id) ? servers : builtIn).push(o.id);
  return { builtIn, servers };
}

/** What a picker entry reads: `Docker`, `Kubernetes (not provisioned)`, `box-1 (online)`. */
export function optionText(option: PickerOption, servers: readonly Watched[] = []): string {
  if (isServerRunner(option.id)) {
    const server = servers.find((s) => s.runner === option.id);
    return server ? `${server.name} (${statusView(server.status).short})` : label(option.id);
  }
  return option.provisioned ? label(option.id) : `${label(option.id)} (not provisioned)`;
}

/** Why work can't start on the chosen server right now; `null` when it can, or it's no server. */
export function serverWarning(
  runner: string,
  servers: readonly Watched[],
): { title: string; text: string } | null {
  const server = isServerRunner(runner) ? servers.find((s) => s.runner === runner) : undefined;
  if (server?.status === "offline") {
    return {
      title: `${server.name} is offline`,
      text: "Work can't start on it until its agent reconnects. Check the agent on the machine, or pick another runner.",
    };
  }
  if (server?.status === "pending") {
    return {
      title: `${server.name} hasn't connected yet`,
      text: "Run its install command on the machine; work can start once the agent connects.",
    };
  }
  return null;
}

// ── clouds and the add-server form ──────────────────────────────────────────

const WHOLE = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  maximumFractionDigits: 0,
});
const CENTS = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
});

/** Cents per month as dollars: `$6/month`, `$12.50/month`. */
export function monthly(minor: unknown): string {
  if (typeof minor !== "number" || !Number.isFinite(minor)) return "—";
  return `${(minor % 100 === 0 ? WHOLE : CENTS).format(minor / 100)}/month`;
}

/** A size in the picker: `Small · 1 vCPU · 1 GB · $6/month`. */
export function sizeLabel(size: Size): string {
  return [
    size.name,
    vcpus(size.millicpu),
    memory(size.memory_mib),
    monthly(size.monthly_minor),
  ].join(" · ");
}

/** A region in the picker: `New York (nyc3)`. */
export function regionLabel(region: Region): string {
  return region.name && region.name !== region.key ? `${region.name} (${region.key})` : region.key;
}

/** A cloud at a glance: `6 sizes from $4/month · 9 regions`. */
export function cloudSummary(cloud: Pick<Cloud, "sizes" | "regions">): string {
  const parts: string[] = [];
  const prices = cloud.sizes.map((s) => s.monthly_minor).filter((p) => Number.isFinite(p));
  if (cloud.sizes.length > 0) {
    const count = `${cloud.sizes.length} ${cloud.sizes.length === 1 ? "size" : "sizes"}`;
    parts.push(prices.length > 0 ? `${count} from ${monthly(Math.min(...prices))}` : count);
  }
  if (cloud.regions.length > 0) {
    parts.push(`${cloud.regions.length} ${cloud.regions.length === 1 ? "region" : "regions"}`);
  }
  return parts.join(" · ");
}

const TOKEN_HINT: Record<string, string> = {
  digitalocean:
    "A personal access token with write access, from API → Tokens in the DigitalOcean control panel.",
};

/** Where a cloud's API token comes from. */
export function tokenHint(cloud: Pick<Cloud, "id" | "name">): string {
  return (
    lookup(TOKEN_HINT, cloud.id) ??
    `An API token from your ${cloud.name} account that can create and delete servers.`
  );
}

/** The kinds of server this team can add: its own always; managed and cloud when offered. */
export function kindsOffered(
  clouds: readonly Pick<Cloud, "managed" | "connected">[],
): ServerKind[] {
  const kinds: ServerKind[] = ["byo"];
  if (clouds.some((c) => c.managed)) kinds.push("managed");
  if (clouds.some((c) => c.connected)) kinds.push("cloud");
  return kinds;
}

/** The clouds a kind of server can be created in. */
export function providersFor<C extends Pick<Cloud, "managed" | "connected">>(
  kind: ServerKind,
  clouds: readonly C[],
): C[] {
  if (kind === "managed") return clouds.filter((c) => c.managed);
  if (kind === "cloud") return clouds.filter((c) => c.connected);
  return [];
}

/** The size a new server starts with: `small`, as the server defaults, else the first. */
export function defaultSize(cloud: Pick<Cloud, "sizes">): string {
  return (cloud.sizes.find((s) => s.key === "small") ?? cloud.sizes[0])?.key ?? "";
}

/** The region a new server starts with: the cloud's first, as the server defaults. */
export function defaultRegion(cloud: Pick<Cloud, "regions">): string {
  return cloud.regions[0]?.key ?? "";
}

/** The price under the size picker, and who bills it (with Ever's time charge, given rates). */
export function priceNote(
  kind: ServerKind,
  cloud: Pick<Cloud, "name">,
  size: Pick<Size, "monthly_minor"> | undefined,
  rates?: ByoRates | null,
): string {
  if (!size || kind === "byo") return "";
  const price = monthly(size.monthly_minor);
  if (kind === "managed") return `${price}, metered by the minute while it's online.`;
  const listed = `${price} at ${cloud.name}'s list price, billed to your ${cloud.name} account`;
  return rates
    ? `${listed}; Ever adds ${fee(rates.node_month_minor)}/node/month, billed by the hour (min ${fee(rates.cluster_minimum_minor)}/cluster each month).`
    : `${listed}.`;
}

export interface ServerForm {
  name: string;
  kind: ServerKind;
  provider: string;
  size: string;
  region: string;
}

/** `POST /v1/compute/servers`: a name for a server of your own; where and how big for the rest. */
export function createBody(form: ServerForm): {
  name: string;
  kind?: ServerKind;
  provider?: string;
  size?: string;
  region?: string;
} {
  const name = form.name.trim();
  if (form.kind === "byo") return { name };
  return {
    name,
    kind: form.kind,
    ...(form.provider ? { provider: form.provider } : {}),
    ...(form.size ? { size: form.size } : {}),
    ...(form.region ? { region: form.region } : {}),
  };
}

// ── refusals ────────────────────────────────────────────────────────────────

/** Why a write was refused, for what the dialog offers next. */
export type Refusal = "billing" | "access" | "not-configured" | "other";

/** The role check's refusals; every other 403 here comes from billing (plan or pause). */
const ACCESS = /your role does not include|not scoped for|requires signing in|sign in required/i;

/**
 * `billing`: the plan doesn't include servers and clouds (R120), or the team is paused — both are
 * resolved in Billing. `not-configured`: this installation has no cloud account (managed servers).
 */
export function refusal(error: unknown): Refusal {
  if (typeof error !== "object" || error === null) return "other";
  const { status, kind, detail } = error as { status?: unknown; kind?: unknown; detail?: unknown };
  if (status === 403)
    return typeof detail === "string" && ACCESS.test(detail) ? "access" : "billing";
  if (kind === "not-configured") return "not-configured";
  return "other";
}

// ── a server's page ─────────────────────────────────────────────────────────

/** The address of a server's page. */
export function serverHref(id: string): string {
  return `/infrastructure/servers/${encodeURIComponent(id)}`;
}

/** How the agent is connected, in words: `Connected (WebSocket)`, `Offline`. */
export function linkView(link: Link | null | undefined): { label: string; detail: string } {
  if (!link || link.mode === "offline") {
    return { label: "Offline", detail: "The agent has no link to Ever One now." };
  }
  if (link.mode === "ws") {
    return { label: "Connected", detail: "Over a WebSocket the agent opened." };
  }
  if (link.mode === "long-poll") {
    return {
      label: "Connected",
      detail:
        "Over plain HTTPS (a proxy refused WebSockets); the agent tries a WebSocket again every five minutes.",
    };
  }
  return { label: "Connected", detail: `Over ${link.mode}.` };
}

/** One line of what a server's host is: a label and its value. */
export interface FactRow {
  label: string;
  value: string;
}

const join = (parts: (string | undefined | null | false)[], separator = " · ") =>
  parts.filter((p): p is string => text(p)).join(separator);

/**
 * A host's facts as rows a person reads, in a fixed order, leaving out what the agent did not
 * report: system, kernel, architecture, CPU, memory, engine, cgroup and init, disks, addresses,
 * GPUs, virtualization, cloud.
 */
export function factRows(facts: Facts | null | undefined): FactRow[] {
  if (!facts || typeof facts !== "object") return [];
  const rows: FactRow[] = [];
  const add = (label: string, value: string) => {
    if (text(value)) rows.push({ label, value });
  };
  const d = facts.distribution;
  add("System", join([d?.name || join([d?.id, d?.version], " "), facts.os && !d ? facts.os : ""]));
  add("Kernel", facts.kernel ?? "");
  add("Architecture", facts.arch ?? "");
  add(
    "CPU",
    join([
      facts.cpu_model,
      positive(facts.cpus) ? `${facts.cpus} ${facts.cpus === 1 ? "CPU" : "CPUs"}` : "",
    ]),
  );
  add("Memory", positive(facts.memory_mib) ? memory(facts.memory_mib) : "");
  const e = facts.engine;
  add(
    "Container engine",
    e
      ? join([
          join([e.name, e.version], " "),
          e.api_version ? `API ${e.api_version}` : "",
          e.rootless ? "rootless" : "",
        ])
      : "",
  );
  add(
    "Init",
    join([
      facts.cgroup ? `cgroup ${facts.cgroup}` : "",
      facts.systemd === true ? "systemd" : facts.systemd === false ? "no systemd" : "",
    ]),
  );
  for (const disk of facts.disks ?? []) {
    if (!disk || !text(disk.mount)) continue;
    add(
      `Disk ${disk.mount}`,
      join([
        disk.fs,
        positive(disk.size_mib)
          ? `${memory(Math.max(0, disk.free_mib))} free of ${memory(disk.size_mib)}`
          : "",
      ]),
    );
  }
  const a = facts.addresses;
  add("Public addresses", join([...(a?.public_v4 ?? []), ...(a?.public_v6 ?? [])], ", "));
  add("Private addresses", join([...(a?.private_v4 ?? []), ...(a?.private_v6 ?? [])], ", "));
  add("GPUs", (facts.gpus ?? []).filter(text).join(", ") || (facts.gpu === true ? "Present" : ""));
  add(
    "Virtualization",
    facts.virtualization === "none" ? "None (bare metal)" : (facts.virtualization ?? ""),
  );
  add("Cloud", join([facts.provider_hint, facts.region_hint]));
  return rows;
}
