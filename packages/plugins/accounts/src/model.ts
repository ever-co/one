/**
 * What the connected-accounts screens read from the API and say in words (spec 081 §7): the
 * providers and how each connects, a connection's state, a refusal's reason, an adoption, an
 * import's plan.
 * Pure functions over answers of unknown shape: a field of the wrong type reads as missing.
 * Nothing here holds a credential's value: a connect body is made and sent, never kept.
 */
import type { PlanRow, StatusIcon, StatusTone } from "@ever-one/ui";

// ── reading unknown answers ──────────────────────────────────────────────────

/** `value` when it is a plain object, else `{}`. */
export function record(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

/** `value` when it is an array, else `[]`. */
export function list(value: unknown): unknown[] {
  return Array.isArray(value) ? value : [];
}

/** A string, a number as text, else `""`. */
export function text(value: unknown): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  return "";
}

const texts = (value: unknown): string[] => list(value).map(text).filter(Boolean);

// ── providers ────────────────────────────────────────────────────────────────

/** One field a connect method asks for (`accounts.providers`). */
export interface Field {
  name: string;
  label: string;
  /** Its value is a secret: typed password-style, never shown back. */
  secret: boolean;
  /** The value spans lines (a key file): a text area, and "paste from file". */
  multiline: boolean;
  help: string;
}

/** One way to connect, with its fields and the scopes the credential needs. */
export interface Method {
  method: string;
  fields: Field[];
  scopes: string;
}

export interface Provider {
  id: string;
  title: string;
  /** `cloud`, `platform` or `dns`. */
  family: string;
  /** The discovery source its accounts are places of (`account.<id>`). */
  sourceKind: string;
  methods: Method[];
  /** The item kinds it lists. */
  kinds: string[];
}

export function providersOf(answer: unknown): Provider[] {
  return list(record(answer).providers).flatMap((raw) => {
    const p = record(raw);
    const id = text(p.id);
    if (!id) return [];
    return [
      {
        id,
        title: text(p.title) || id,
        family: text(p.family),
        sourceKind: text(p.source_kind) || `account.${id}`,
        methods: list(p.methods).map((m) => {
          const method = record(m);
          return {
            method: text(method.method),
            scopes: text(method.scopes),
            fields: list(method.fields).map((f) => {
              const field = record(f);
              return {
                name: text(field.name),
                label: text(field.label) || text(field.name),
                secret: field.secret === true,
                multiline: field.multiline === true,
                help: text(field.help),
              };
            }),
          };
        }),
        kinds: texts(p.kinds),
      },
    ];
  });
}

export interface PreviewServer {
  id: string;
  name: string;
  details: string;
  hardware: string;
}

/** Project only server facts meant for display. A malformed response is not an empty project. */
export function previewServersOf(answer: unknown): PreviewServer[] {
  const preview = record(answer);
  if (
    preview.mode !== "preview" ||
    preview.provider !== "hetzner" ||
    !Array.isArray(preview.items)
  ) {
    throw new Error("Invalid inventory preview");
  }
  return preview.items.map((raw) => {
    const item = record(raw);
    const id = text(item.id);
    if (item.kind !== "cloud.server" || !id) throw new Error("Invalid preview server");
    const facts = record(item.facts);
    const withUnit = (value: unknown, unit: string) => text(value) && `${text(value)} ${unit}`;
    return {
      id,
      name: text(item.name),
      details: [facts.status, facts.region, facts.size, facts.ipv4]
        .map(text)
        .filter(Boolean)
        .join(" · "),
      hardware: [
        withUnit(facts.vcpus, "vCPU"),
        withUnit(facts.memory_gb, "GB RAM"),
        withUnit(facts.disk_gb, "GB disk"),
        text(facts.architecture),
      ]
        .filter(Boolean)
        .join(" · "),
    };
  });
}

/** The families in the order the connect dialog shows them, with their headings. */
export const FAMILIES = [
  { id: "cloud", title: "Cloud" },
  { id: "platform", title: "Platform" },
  { id: "dns", title: "DNS" },
] as const;

/** The providers by family, in the dialog's order; a family nobody has is left out. */
export function providerGroups(providers: Provider[]): { title: string; providers: Provider[] }[] {
  const known = new Set<string>(FAMILIES.map((f) => f.id));
  const groups: { title: string; providers: Provider[] }[] = FAMILIES.map((f) => ({
    title: f.title,
    providers: providers.filter((p) => p.family === f.id),
  }));
  groups.push({ title: "Other", providers: providers.filter((p) => !known.has(p.family)) });
  return groups.filter((g) => g.providers.length > 0);
}

/** The fake provider: for tests and demos, registered only where an operator turned it on. */
export const isTestProvider = (p: Pick<Provider, "id">) => p.id === "fake";

/** A method's name in words, for its tab. */
export function methodWords(method: string): string {
  switch (method) {
    case "token":
      return "API token";
    case "key_pair":
      return "Key pair";
    case "service_account":
      return "Service account";
    case "oauth":
      return "Sign in";
    default:
      return method;
  }
}

/** The item kinds in words, for chips and missing-scope lines. */
const KIND_WORDS: Record<string, string> = {
  "cloud.server": "Servers",
  "cloud.sandbox": "Sandboxes",
  "cloud.volume": "Volumes",
  "cloud.snapshot": "Snapshots",
  "cloud.address": "Reserved addresses",
  "cloud.firewall": "Firewalls",
  "cloud.balancer": "Load balancers",
  "cloud.database": "Managed databases",
  "cloud.bucket": "Buckets",
  "cloud.cluster": "Kubernetes clusters",
  "dns.zone": "DNS zones",
  "app.project": "Projects",
};

export function kindWords(kind: string): string {
  return Object.hasOwn(KIND_WORDS, kind) ? (KIND_WORDS[kind] as string) : kind;
}

/** The fields a method still needs before it can be sent: every one of them, non-blank. */
export function missingFields(method: Method, values: Record<string, string>): string[] {
  return method.fields.filter((f) => !(values[f.name] ?? "").trim()).map((f) => f.name);
}

/**
 * The connect request (`POST /v1/accounts`). A single-line value loses the spaces and line end a
 * paste brings; a multi-line one (a key file) is sent as it is. Made when sent, never kept.
 */
export function connectBody(
  provider: string,
  method: Method,
  name: string,
  values: Record<string, string>,
): { provider: string; name?: string; method: string; fields: Record<string, string> } {
  const fields: Record<string, string> = {};
  for (const f of method.fields) {
    const value = values[f.name] ?? "";
    fields[f.name] = f.multiline ? value : value.trim();
  }
  const named = name.trim();
  return { provider, ...(named ? { name: named } : {}), method: method.method, fields };
}

// ── connections ──────────────────────────────────────────────────────────────

export interface Connection {
  id: string;
  provider: string;
  sourceKind: string;
  family: string;
  name: string;
  method: string;
  /** The account at the provider: its id and name there. */
  externalId: string;
  externalName: string;
  kindsReadable: string[];
  kindsMissing: string[];
  state: string;
  lastError: string;
  verifiedAt: string | null;
  notBefore: string | null;
  /** The credential could not be erased three times in a row: an admin must look. */
  eraseFailing: boolean;
}

export function connectionOf(raw: unknown): Connection {
  const c = record(raw);
  const credential = record(c.credential);
  const provider = text(c.provider);
  return {
    id: text(c.id),
    provider,
    sourceKind: text(c.source_kind) || `account.${provider}`,
    family: text(c.family),
    name: text(c.name),
    method: text(c.method),
    externalId: text(c.external_id),
    externalName: text(c.external_name),
    kindsReadable: texts(c.kinds_readable),
    kindsMissing: texts(c.kinds_missing),
    state: text(c.state),
    lastError: text(c.last_error),
    verifiedAt: text(c.verified_at) || null,
    notBefore: text(c.not_before) || null,
    eraseFailing: credential.erase_failing === true,
  };
}

export function connectionsOf(answer: unknown): { rows: Connection[]; next: string | null } {
  const a = record(answer);
  return {
    rows: list(a.accounts)
      .map(connectionOf)
      .filter((c) => c.id),
    next: text(a.next) || null,
  };
}

/** A connection's state as a chip: the words a person reads, never the colour alone. */
export function stateView(state: string): { tone: StatusTone; label: string; icon: StatusIcon } {
  switch (state) {
    case "ok":
      return { tone: "success", label: "Connected", icon: "check" };
    case "degraded":
      return { tone: "warning", label: "Reads less than before", icon: "warning" };
    case "revoked":
      return { tone: "danger", label: "Refused by the provider", icon: "error" };
    case "disconnected":
      return { tone: "neutral", label: "Disconnected", icon: "stopped" };
    case "pending":
      return { tone: "progress", label: "Connecting", icon: "spinner" };
    default:
      return { tone: "neutral", label: state || "Unknown", icon: "dashed" };
  }
}

/** What the state means for the person, when there is something to do; `""` when there is not. */
export function stateAdvice(c: Pick<Connection, "state" | "kindsMissing" | "lastError">): string {
  switch (c.state) {
    case "degraded":
      return c.kindsMissing.length > 0
        ? `The credential no longer reads ${c.kindsMissing.map(kindWords).join(", ")}. Give it the scope back, then verify.`
        : "The credential reads less than when it was connected. Verify it once its scope is back.";
    case "revoked":
      return "The provider refuses the credential: scans stopped. Connect the account again with a new one.";
    default:
      return "";
  }
}

/** A credential that could not be erased three times in a row, in words (the list and the card). */
export const ERASE_FAILING =
  "Its credential could not be erased three times in a row. A team admin should look at the secrets backend.";

/**
 * What the list says under a connection's state: what to do about it, else that its credential
 * could not be erased (a disconnected connection is listed only then); `""` when there is nothing
 * to do.
 */
export function listAdvice(
  c: Pick<Connection, "state" | "kindsMissing" | "lastError" | "eraseFailing">,
): string {
  return stateAdvice(c) || (c.eraseFailing ? ERASE_FAILING : "");
}

/** Whether a connection can be disconnected: one disconnected already cannot (the server refuses). */
export const mayDisconnect = (c: Pick<Connection, "state">) => c.state !== "disconnected";

/** The connection's provider in words: its title when the installation lists it. */
export function providerTitle(id: string, providers: Provider[]): string {
  return providers.find((p) => p.id === id)?.title ?? id;
}

/** A place of discovery's sources answer, as the accounts list reads it (last scan, items). */
export interface PlaceSummary {
  lastScan: string | null;
  /** What the last scan found; `null` while it runs, when it failed, or with none. */
  items: number | null;
  /** The last scan's status (`running`, `ok`, `partial`, `failed`); `""` when unknown. */
  status: string;
}

/**
 * The places of `GET /v1/discovery/sources`, by `<kind>/<id>`. A scan that runs or failed found
 * nothing to count yet: its items read as unknown, not as 0.
 */
export function placesOf(answer: unknown): Map<string, PlaceSummary> {
  const out = new Map<string, PlaceSummary>();
  for (const raw of list(record(answer).sources)) {
    const p = record(raw);
    const scan = record(p.last_scan);
    const status = text(scan.status);
    const counted = status !== "running" && status !== "failed";
    out.set(`${text(p.kind)}/${text(p.id)}`, {
      lastScan: text(scan.finished_at) || text(scan.started_at) || null,
      items: counted && typeof scan.items === "number" ? scan.items : null,
      status,
    });
  }
  return out;
}

/** A place's last scan in words, for the list: "never", "scanning now", "failed 5 minutes ago". */
export function scanWords(place: PlaceSummary | null, now: number): string {
  if (!place?.lastScan) return "never";
  if (place.status === "running") return "scanning now";
  const when = ago(place.lastScan, now);
  return place.status === "failed" ? `failed ${when}` : when;
}

/** The Found page of a connection (H59's page, the connection as a place). */
export function foundHref(c: Pick<Connection, "sourceKind" | "id">): string {
  return `/discovery/${encodeURIComponent(c.sourceKind)}/${encodeURIComponent(c.id)}`;
}

/** "3 minutes ago", "2 hours ago", "on 14 Nov": how long ago `iso` was, from `now`. */
export function ago(iso: string | null, now: number): string {
  if (!iso) return "never";
  const at = Date.parse(iso);
  if (Number.isNaN(at)) return "never";
  const seconds = Math.max(0, Math.round((now - at) / 1000));
  if (seconds < 60) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes} minute${minutes === 1 ? "" : "s"} ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours} hour${hours === 1 ? "" : "s"} ago`;
  return `on ${new Date(at).toLocaleDateString("en", { day: "numeric", month: "short" })}`;
}

// ── refusals ─────────────────────────────────────────────────────────────────

/**
 * The reason of an `accounts` refusal: the problem's detail starts with it (`credential_refused:
 * …`). `""` for anything else.
 */
export function reasonOf(error: unknown): string {
  const detail =
    error !== null && typeof error === "object" && "detail" in error
      ? text((error as { detail: unknown }).detail)
      : "";
  return detail.match(/^([a-z]+(?:_[a-z]+)*):/)?.[1] ?? "";
}

/** The refusal's own words, without its reason. */
export function refusalDetail(error: unknown): string {
  const detail =
    error !== null && typeof error === "object" && "detail" in error
      ? text((error as { detail: unknown }).detail)
      : "";
  return detail.replace(/^[a-z]+(?:_[a-z]+)*:\s*/, "").trim();
}

/**
 * What a refused connect means, and where it points: the credential's fields (refused, or of a
 * shape the provider does not take), the name, or nothing (the provider, a limit).
 */
export function connectRefusal(error: unknown): {
  title: string;
  description: string;
  /** The credential's fields are what was refused: highlight them. */
  fields: boolean;
  /** Trying again as it is may work (the provider, the backend or a limit). */
  retry: boolean;
} {
  switch (reasonOf(error)) {
    case "credential_refused":
      return {
        title: "The provider refused the credential",
        description:
          "Check it is the whole value, for the right account, and still valid. Nothing was saved.",
        fields: true,
        retry: false,
      };
    case "credential_invalid":
      return {
        title: "That credential is not of the shape this provider takes",
        description: refusalDetail(error) || "Check each field. Nothing was saved.",
        fields: true,
        retry: false,
      };
    case "nothing_readable":
      return {
        title: "The credential may read nothing",
        description:
          "It is valid, but every list the provider has was refused. Give it read scope (below), then connect again. Nothing was saved.",
        fields: true,
        retry: false,
      };
    case "already_connected":
      return {
        title: "This account is connected already",
        description: refusalDetail(error) || "The team has a connection to it: use that one.",
        fields: false,
        retry: false,
      };
    case "provider_unavailable":
      return {
        title: "The provider did not answer",
        description: "Nothing was saved. Try again in a moment.",
        fields: false,
        retry: true,
      };
    case "backend_failed":
      return {
        title: "The credential could not be stored",
        description: "The team's secrets backend refused it, and nothing was kept. Try again.",
        fields: false,
        retry: true,
      };
    case "connect_rate_limited":
      return {
        title: "Too many connects",
        description: "A team connects at most ten accounts a minute. Try again in a minute.",
        fields: false,
        retry: true,
      };
    // A refusal it does not know (a 403, a network error): trying again as it is may not help, so
    // the button stays "Verify and connect".
    default:
      return {
        title: "Not connected",
        description: refusalDetail(error) || "The account could not be connected.",
        fields: false,
        retry: false,
      };
  }
}

// ── adoptions ────────────────────────────────────────────────────────────────

export interface Adoption {
  id: string;
  connection: string;
  itemKey: string;
  server: string;
  method: string;
  /** The SSH bootstrap's program, while there is one. */
  program: string;
  state: string;
}

export function adoptionOf(raw: unknown): Adoption {
  const a = record(raw);
  return {
    id: text(a.id),
    connection: text(a.connection),
    itemKey: text(a.item_key),
    server: text(a.server),
    method: text(a.method),
    program: text(a.program),
    state: text(a.state),
  };
}

/** An adoption's state as a chip. */
export function adoptionView(state: string): { tone: StatusTone; label: string; icon: StatusIcon } {
  switch (state) {
    case "waiting_link":
      return { tone: "progress", label: "Waiting for the agent", icon: "spinner" };
    case "bootstrapping":
      return { tone: "progress", label: "Installing over SSH", icon: "spinner" };
    case "joined":
      return { tone: "success", label: "Joined", icon: "check" };
    case "expired":
      return { tone: "danger", label: "Expired", icon: "error" };
    case "released":
      return { tone: "neutral", label: "Released", icon: "stopped" };
    case "mismatch":
      return { tone: "danger", label: "Linked from another machine", icon: "error" };
    default:
      return { tone: "neutral", label: state || "Unknown", icon: "dashed" };
  }
}

/** An adoption that is over: nothing more to wait for (`mismatch`: the command ran on another
 * machine, as the CLI ends at it too). */
export const adoptionSettled = (state: string) =>
  state === "joined" || state === "expired" || state === "released" || state === "mismatch";

/** The install commands an adopt answers once (`docker`, `binary`, `node`), in the tabs' order. */
export function installCommands(value: unknown): { id: string; label: string; command: string }[] {
  const all = record(value);
  return [
    { id: "docker", label: "Docker" },
    { id: "binary", label: "Ever One binary" },
    { id: "node", label: "Agent only" },
  ].flatMap((c) => (text(all[c.id]) ? [{ ...c, command: text(all[c.id]) }] : []));
}

/** An SSH target typed in: `host`, `user`, `port` (22 when blank). `null` when not usable. */
export function sshTarget(
  host: string,
  user: string,
  port: string,
): { host: string; user: string; port: number } | null {
  const h = host.trim();
  const u = user.trim();
  const p = port.trim() === "" ? 22 : Number(port.trim());
  if (!h || !u || !Number.isInteger(p) || p < 1 || p > 65535) return null;
  if (/\s/.test(h) || /\s/.test(u)) return null;
  return { host: h, user: u, port: p };
}

/**
 * The server's public address, to fill in the SSH host: its `ipv4`, else its `ipv6`, as the
 * account contract's `cloud.server` facts name them (`private_ipv4` is not reachable from here).
 */
export function publicAddress(attrs: Record<string, unknown>): string {
  // As the server reads it (`adopt.rs`, `public_address`): trimmed, a blank fact none.
  return text(attrs.ipv4).trim() || text(attrs.ipv6).trim();
}

// ── imports ──────────────────────────────────────────────────────────────────

export interface Finding {
  code: string;
  level: string;
  subject: string;
  fix: string;
  /** What to do next, as the deploy flow's findings name it (`connect_git`); `""` when none. */
  next: string;
}

function findingOf(raw: unknown): Finding {
  const f = record(raw);
  return {
    code: text(f.code),
    level: text(f.level),
    subject: text(f.subject),
    fix: text(f.fix),
    next: text(f.next),
  };
}

/** The sources' page, where the team connects a Git host. */
export const GIT_SETTINGS = "/settings/git";

/** Where a finding's fix is made, when it is on another page: a Git host to connect. */
export function fixHref(f: Finding): { href: string; label: string } | null {
  return f.next === "connect_git" ? { href: GIT_SETTINGS, label: "Connect a Git host" } : null;
}

export interface Variable {
  name: string;
  secretLike: boolean;
  hasDefault: boolean;
}

export interface PlanOp {
  op: string;
  subject: string;
  reuse: boolean;
  input: Record<string, unknown>;
}

/** An import's plan, as `accounts.imports.plan` answers it and the import keeps it. */
export interface Plan {
  source: {
    kind: string;
    connection: string;
    provider: string;
    name: string;
    fileName: string;
  };
  flowInput: Record<string, unknown>;
  variables: Variable[];
  findings: Finding[];
  unmapped: { feature: string; detail: string }[];
  /**
   * The deploy flow's plan, `null` without the deploy flow. Its findings are its own: what blocks
   * it (a repository it cannot read) is only there.
   */
  deploy: { operations: PlanOp[]; blocked: boolean; findings: Finding[] } | null;
  blocked: boolean;
  notDone: string[];
  valuesCopyable: boolean;
  hash: string;
}

export function planOf(raw: unknown): Plan {
  const p = record(raw);
  const source = record(p.source);
  const findings = list(p.findings).map(findingOf);
  const deployRaw = p.deploy_plan;
  const deploy =
    deployRaw !== null && typeof deployRaw === "object"
      ? {
          operations: list(record(deployRaw).operations).map((o) => {
            const op = record(o);
            return {
              op: text(op.op),
              subject: text(op.subject),
              reuse: op.reuse === true,
              input: record(op.input),
            };
          }),
          blocked: record(deployRaw).blocked === true,
          findings: list(record(deployRaw).findings).map(findingOf),
        }
      : null;
  return {
    source: {
      kind: text(source.kind),
      connection: text(source.connection),
      provider: text(source.provider),
      name: text(source.name),
      fileName: text(source.file_name),
    },
    flowInput: record(p.flow_input),
    variables: list(p.variables).map((v) => {
      const variable = record(v);
      return {
        name: text(variable.name),
        secretLike: variable.secret_like === true,
        hasDefault: variable.has_default === true,
      };
    }),
    findings,
    unmapped: list(p.unmapped).map((u) => ({
      feature: text(record(u).feature),
      detail: text(record(u).detail),
    })),
    deploy,
    blocked: p.blocked === true || findings.some((f) => f.level === "blocker"),
    notDone: texts(p.not_done),
    valuesCopyable: p.values_copyable === true,
    hash: text(p.plan_hash),
  };
}

/** An import as `GET /v1/accounts/imports/{id}` answers it. */
export interface Import {
  id: string;
  state: string;
  sourceKind: string;
  fileName: string;
  project: string;
  flow: string;
  plan: Plan | null;
}

export function importOf(raw: unknown): Import {
  const i = record(raw);
  return {
    id: text(i.id) || text(i.import),
    state: text(i.state),
    sourceKind: text(i.source_kind),
    fileName: text(i.file_name),
    project: text(i.project),
    flow: text(i.flow),
    plan: i.plan !== undefined && i.plan !== null ? planOf(i.plan) : null,
  };
}

/** An import's state as a chip. */
export function importView(state: string): { tone: StatusTone; label: string; icon: StatusIcon } {
  switch (state) {
    case "planned":
      return { tone: "info", label: "Planned", icon: "clock" };
    case "applying":
      return { tone: "progress", label: "Importing", icon: "spinner" };
    case "applied":
      return { tone: "success", label: "Imported", icon: "check" };
    case "failed":
      return { tone: "danger", label: "Failed", icon: "error" };
    case "discarded":
      return { tone: "neutral", label: "Discarded", icon: "canceled" };
    default:
      return { tone: "neutral", label: state || "Unknown", icon: "dashed" };
  }
}

/**
 * The plan's findings by level: blockers, then warnings, then the rest. The deploy plan's blockers
 * and warnings follow the import's own; its notes stay out, as its operations already say what it
 * creates.
 */
export function findingsByLevel(plan: Plan): {
  blockers: Finding[];
  warnings: Finding[];
  info: Finding[];
} {
  const deploy = plan.deploy?.findings ?? [];
  const at = (level: string) => [...plan.findings, ...deploy].filter((f) => f.level === level);
  return {
    blockers: at("blocker"),
    warnings: at("warning"),
    info: plan.findings.filter((f) => f.level !== "blocker" && f.level !== "warning"),
  };
}

/** The custom domains the plan says to move (`domain.move`), with what to change. */
export const domainsToMove = (plan: Plan) => plan.findings.filter((f) => f.code === "domain.move");

/**
 * What a variable needs, in words: a value of yours, or nothing (its default, or the provider's
 * value when copying is on).
 */
export function variableNeed(v: Variable, copying: boolean, valuesCopyable: boolean): string {
  if (copying && valuesCopyable) return "Copied from the platform";
  if (v.hasDefault) return "Has a default";
  return "Needs a value";
}

/**
 * The variables still without a value: no default, none typed, and not copied. While one is
 * left, applying would be refused (`plan_blocked`), so the button waits.
 */
export function variablesWithoutValue(
  plan: Plan,
  values: Record<string, string>,
  copying: boolean,
): string[] {
  if (copying && plan.valuesCopyable) return [];
  return plan.variables
    .filter((v) => !v.hasDefault && !(values[v.name] ?? "").length)
    .map((v) => v.name);
}

/** Why "Import and deploy" waits, in words; `""` when it can go. */
export function applyWaits(plan: Plan, values: Record<string, string>, copying: boolean): string {
  if (plan.blocked) {
    const n = findingsByLevel(plan).blockers.length;
    return n > 0
      ? `${n === 1 ? "A blocker is" : `${n} blockers are`} listed: do what ${n === 1 ? "it says" : "they say"}, then plan again.`
      : "The deploy plan is blocked.";
  }
  const left = variablesWithoutValue(plan, values, copying);
  if (left.length > 0) return `Give a value for ${left.join(", ")}.`;
  if (!plan.hash) return "The plan has no hash: plan it again.";
  return "";
}

/**
 * The apply body: the plan's hash and the values typed (only those of the plan's variables). While
 * the values are copied from the platform none is sent: the server puts a given value before a
 * copied one, and the fields say "Copied from the platform".
 */
export function applyBody(
  plan: Plan,
  values: Record<string, string>,
  copying: boolean,
  file?: { name: string; content_base64: string } | null,
): {
  plan_hash: string;
  values: Record<string, string>;
  copy_values: boolean;
  file?: { name: string; content_base64: string };
} {
  const copy = copying && plan.valuesCopyable;
  const given: Record<string, string> = {};
  for (const v of copy ? [] : plan.variables) {
    const value = values[v.name] ?? "";
    if (value.length > 0) given[v.name] = value;
  }
  return {
    plan_hash: plan.hash,
    values: given,
    copy_values: copy,
    ...(file ? { file } : {}),
  };
}

const OP_KINDS: Record<string, string> = {
  ensure_connection: "connection",
  create_project: "project",
  create_environment: "environment",
  create_database: "database",
  create_resource: "app",
  set_variable: "variable",
  register_trigger: "push to deploy",
  deploy: "deployment",
};

/** The deploy plan's operations as `PlanPreview` rows. */
export function planRows(plan: Plan): PlanRow[] {
  return (plan.deploy?.operations ?? []).map((o) => {
    const kind = (Object.hasOwn(OP_KINDS, o.op) ? OP_KINDS[o.op] : undefined) ?? o.op;
    if (o.reuse) return { action: "unchanged", target: o.subject, kind };
    if (o.op === "register_trigger") {
      return { action: "update", target: o.subject, kind, changes: ["deploys every push"] };
    }
    if (o.op === "set_variable") {
      return { action: "update", target: o.subject, kind, changes: ["value set when applied"] };
    }
    return { action: "create", target: o.subject, kind };
  });
}

/**
 * The source's facts the plan section shows: the project, its repository, branch and root, and its
 * commands, which the deploy flow's input holds under `build` (`install`, `build`, `start`). The
 * framework is not part of it: One detects it again, as a note says.
 */
export function sourceFacts(plan: Plan): [string, string][] {
  const f = plan.flowInput;
  const commands = record(f.build);
  const rows: [string, string][] = [
    ["Project", text(f.project)],
    ["Repository", text(f.repository)],
    ["Branch", text(f.ref)],
    ["Root", text(f.root)],
    ["Install", text(commands.install)],
    ["Build", text(commands.build)],
    ["Start", text(commands.start)],
  ];
  return rows.filter(([, value]) => value);
}

/** A value One can generate for a variable: 32 random bytes, base64url, in the browser. */
export function generatedValue(): string {
  const bytes = new Uint8Array(32);
  crypto.getRandomValues(bytes);
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** A project file's text as the API takes it: base64 of its UTF-8 bytes. */
export function fileBody(name: string, content: string): { name: string; content_base64: string } {
  const bytes = new TextEncoder().encode(content);
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return { name, content_base64: btoa(binary) };
}

/** The most a project file may weigh (the API refuses more). */
export const MAX_FILE_BYTES = 1024 * 1024;
