/**
 * The billing page's pure rules: the API shapes, money and meter formatting, plan and standing
 * labels, the cap and top-up bounds, and when the builder heartbeat beats. No Solid, no DOM —
 * `node --test` runs `model.test.mjs` against this file as it is (Node strips the type
 * annotations).
 *
 * Money is integer cents ("minor") everywhere; it becomes dollars only on screen. Billing is by
 * time only (D18 refined, spec 013): machine time, active builder hours and BYO node-hours. The
 * page prints the server's rates and never hard-codes a price.
 */

// ── the API ─────────────────────────────────────────────────────────────────

export type Meter =
  | "runner_seconds"
  | "hosting_minutes"
  | "node_minutes"
  | "byo_server_minutes"
  | "ai_cost_micro_usd"
  | "builder_seconds"
  | "control_plane_cents";

export interface Plan {
  key: string;
  name: string;
  description: string;
  /** A flat price: 0 on every self-serve plan (no flat prices, D18); `null` = arranged with sales. */
  price_minor: number | null;
  /** Whether a subscription stands behind the plan (the server says; never inferred from a price). */
  paid: boolean;
  /** What an active builder hour costs, in micro-dollars (0 = free on this plan). */
  builder_hour_micro_usd: number;
  /** Counts the plan allows: `builders` is advisory (a warning, nothing blocked). */
  limits: Partial<Record<string, number>>;
  self_serve: boolean;
  included: Partial<Record<Meter | string, number>>;
  features: string[];
  /** Nothing is refused, paused or charged: the installation sells nothing. */
  unlimited?: boolean;
}

/** One connected cloud's control-plane charge this period. */
export interface ClusterLine {
  /** `cloud:<provider>` (later `k8s:<id>`). */
  cluster: string;
  node_minutes: number;
  fee_minor: number;
}

/** The time rates the server bills at (the page prints them, never its own numbers). */
export interface Rates {
  /** The current plan's builder rate. */
  builder_hour_micro_usd: number;
  byo_server_month_minor: number;
  node_month_minor: number;
  hours_per_month: number;
  cluster_minimum_minor: number;
}

export type Status = "none" | "trialing" | "active" | "past_due" | "canceled" | "paused";
export type Standing = "active" | "past_due" | "canceled" | "paused_by_cap" | "trial_paused";

export interface UsageLine {
  meter: Meter | string;
  used: number;
  included: number;
  overage_minor: number;
}

/** `GET /v1/billing`. */
export interface Overview {
  provider: string | null;
  /** The plan that applies now (a lapsed subscription falls back to Hobby). */
  plan: Plan;
  /** The plan the subscription names, live or not. */
  subscribed_plan: string;
  status: Status | string;
  standing: Standing | string;
  /** Why metered work is paused, and how to resume it; `null` while it may run. */
  reason: string | null;
  period_start: string;
  period_end: string;
  cancel_at_period_end: boolean;
  usage: UsageLine[];
  spent_minor: number;
  cap_minor: number;
  credit_minor: number;
  limit_minor: number;
  percent: number;
  /** At or past the alert threshold (75%). */
  alert: boolean;
  plans: Plan[];
  can_manage: boolean;
  synced_at: string | null;
  /** Builders in the team (members whose role does more than read), and the plan's allowance. */
  builders: { count: number; allowance: number | null };
  /** Connected clouds' control-plane charges this period. */
  clusters: ClusterLine[];
  /** `null` where nothing is charged. */
  rates: Rates | null;
}

/** `GET /v1/billing/usage`: newest first, paged by `before=<at>`. */
export interface UsageEvent {
  id: string;
  meter: Meter | string;
  quantity: number;
  at: string;
  source: string;
  detail: string | null;
}

/** `POST /v1/billing/checkout`: a hosted checkout to go to, or a plan switched in place. */
export type CheckoutAnswer = { url: string; id: string } | { changed: true; plan: string };

// ── money ───────────────────────────────────────────────────────────────────

const USD = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
});

/** Cents as dollars: `$1,234.50`. */
export function money(minor: unknown): string {
  return typeof minor === "number" && Number.isFinite(minor) ? USD.format(minor / 100) : "—";
}

/** Micro-dollars per hour as the rate people read: `$0.10`. */
export function hourly(micro: number): string {
  return USD.format(micro / 1_000_000);
}

/**
 * A plan's price, by time only: `$0.10 / active builder hour` on a paid plan with a builder rate,
 * `Free` otherwise, or `Contact sales` when sales arranges it. Never a flat monthly price.
 */
export function price(
  plan: Pick<Plan, "price_minor"> & Partial<Pick<Plan, "paid" | "builder_hour_micro_usd">>,
): string {
  if (plan.price_minor === null || plan.price_minor === undefined) return "Contact sales";
  const rate = plan.builder_hour_micro_usd ?? 0;
  if (plan.paid && rate > 0) return `${hourly(rate)} / active builder hour`;
  return "Free";
}

/** Dollars typed by a person (`20`, `20.5`, `$1,000`) as cents; `null` when it is not money. */
export function parseDollars(text: string): number | null {
  const t = text.trim().replace(/^\$/, "").replace(/,/g, "");
  if (!/^\d+(\.\d{1,2})?$/.test(t)) return null;
  const [whole = "0", fraction = ""] = t.split(".");
  return Number(whole) * 100 + Number(fraction.padEnd(2, "0"));
}

/** Cents as the dollars a person would type back: `100`, `12.50`. */
export function dollarsInput(minor: number): string {
  return minor % 100 === 0 ? String(minor / 100) : (minor / 100).toFixed(2);
}

export const CAP_MAX_MINOR = 100_000_000;
export const TOP_UP_MIN_MINOR = 500;
export const TOP_UP_MAX_MINOR = 1_000_000;

/** What is wrong with a spend cap, or `null`. */
export function capError(minor: number | null): string | null {
  if (minor === null) return "Enter an amount in dollars, like 100.";
  if (minor < 0 || minor > CAP_MAX_MINOR) return "The cap is between $0 and $1,000,000.";
  return null;
}

/** What is wrong with a top-up, or `null`. */
export function topUpError(minor: number | null): string | null {
  if (minor === null) return "Enter an amount in dollars, like 20.";
  if (minor < TOP_UP_MIN_MINOR || minor > TOP_UP_MAX_MINOR) {
    return `A top-up is between ${money(TOP_UP_MIN_MINOR)} and ${money(TOP_UP_MAX_MINOR)}.`;
  }
  return null;
}

// ── meters ──────────────────────────────────────────────────────────────────

/** `table[key]`, own entries only: a server string like "constructor" is not a label. */
function lookup<T>(table: Record<string, T>, key: unknown): T | undefined {
  return typeof key === "string" && Object.hasOwn(table, key) ? table[key] : undefined;
}

const METER: Record<string, { label: string; hint: string }> = {
  runner_seconds: { label: "Runner time", hint: "Consoles, builds and tasks." },
  hosting_minutes: { label: "Hosting", hint: "Served environments, by the minute." },
  node_minutes: { label: "Nodes", hint: "Ever-hosted nodes, by the minute." },
  byo_server_minutes: {
    label: "Your servers",
    hint: "BYO servers under management, by the month.",
  },
  ai_cost_micro_usd: { label: "AI", hint: "Model cost, passed through at cost." },
  builder_seconds: {
    label: "Builder time",
    hint: "Active builder hours, metered per minute. Viewers are free.",
  },
  control_plane_cents: {
    label: "Your clouds and clusters",
    hint: "Per node, billed by the hour, with a minimum per cluster each month.",
  },
};

export function meterLabel(meter: unknown): string {
  return lookup(METER, meter)?.label ?? (typeof meter === "string" && meter ? meter : "Meter");
}

/**
 * A meter's one-line explanation, with the server's rates when they are known (`null`: nothing is
 * charged).
 */
export function meterHint(
  meter: unknown,
  rates?: Pick<
    Rates,
    "byo_server_month_minor" | "node_month_minor" | "cluster_minimum_minor"
  > | null,
): string {
  if (rates && meter === "byo_server_minutes") {
    return `BYO servers under management, ${wholeDollars(rates.byo_server_month_minor)} per server per month.`;
  }
  if (rates && meter === "control_plane_cents") {
    return `${wholeDollars(rates.node_month_minor)} per node per month, billed by the hour, with a ${wholeDollars(rates.cluster_minimum_minor)} minimum per cluster each month.`;
  }
  if (rates === null && meter === "control_plane_cents") {
    return "Clouds and clusters under management, by the node.";
  }
  return lookup(METER, meter)?.hint ?? "";
}

const grouped = new Intl.NumberFormat("en-US", { maximumFractionDigits: 1 });

/** Hours and minutes: `45s`, `12 min`, `3h 05m`, `1,666.7 h`. */
function duration(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  const hours = s / 3600;
  if (hours < 100) {
    const h = Math.floor(hours);
    const m = Math.floor((s % 3600) / 60);
    return m ? `${h}h ${String(m).padStart(2, "0")}m` : `${h} h`;
  }
  return `${grouped.format(hours)} h`;
}

/** Micro-dollars as dollars; a partial cent shows, so small AI costs never read as zero. */
function microDollars(micro: number): string {
  if (micro === 0) return "$0.00";
  const dollars = micro / 1_000_000;
  if (Math.abs(dollars) < 0.01) return "<$0.01";
  return USD.format(dollars);
}

/** One meter's quantity, in the unit people read it in (time as h/min, AI as dollars). */
export function quantity(meter: unknown, value: unknown): string {
  if (typeof value !== "number" || !Number.isFinite(value)) return "—";
  switch (meter) {
    case "runner_seconds":
    case "builder_seconds":
      return duration(value);
    case "control_plane_cents":
      return money(value);
    case "hosting_minutes":
    case "node_minutes":
    case "byo_server_minutes":
      return duration(value * 60);
    case "ai_cost_micro_usd":
      return microDollars(value);
    default:
      return grouped.format(value);
  }
}

/** How full a meter is, 0–100, and whether it went past what is included. */
export function fill(line: Pick<UsageLine, "used" | "included">): {
  percent: number;
  over: boolean;
} {
  if (line.included <= 0) return { percent: line.used > 0 ? 100 : 0, over: line.used > 0 };
  const percent = Math.min(100, Math.round((line.used / line.included) * 100));
  return { percent, over: line.used > line.included };
}

/** What the usage section says above the meters. */
export function usageNote(plan: Pick<Plan, "name" | "unlimited">): string {
  if (plan.unlimited) return "What the team used. This installation limits and charges nothing.";
  return `What ${plan.name} includes, and what went past it.`;
}

/** Why the spend cap does nothing on a plan that is not paid. */
export function unpaidCapNote(o: {
  plan: Pick<Plan, "name" | "unlimited">;
  credit_minor: number;
}): string {
  if (o.plan.unlimited) {
    return "This installation charges nothing, so the cap doesn't apply and work never pauses.";
  }
  return `On ${o.plan.name} the cap doesn't apply: past the included time, only credit (${money(o.credit_minor)}) keeps metered work going.`;
}

/** The meters a plan includes, in a fixed order, as `Runner time 1 h`. */
export function includedSummary(plan: Pick<Plan, "included">): string[] {
  return Object.keys(METER)
    .filter((m) => typeof plan.included?.[m] === "number" && (plan.included[m] ?? 0) > 0)
    .map((m) => `${meterLabel(m)}: ${quantity(m, plan.included[m])}`);
}

// ── labels ──────────────────────────────────────────────────────────────────

const PROVIDER: Record<string, string> = { stripe: "Stripe", fake: "Test payments" };

/** The payments provider, by name; `null` = none configured. */
export function providerLabel(provider: unknown): string {
  if (typeof provider !== "string" || !provider) return "not configured on this installation";
  return lookup(PROVIDER, provider) ?? provider;
}

const FEATURE: Record<string, string> = {
  byo_servers: "Your own servers",
  byo_clouds: "Your own clouds",
  byo_kubernetes: "Your own Kubernetes",
  sso: "Single sign-on",
};

export function featureLabel(feature: string): string {
  return lookup(FEATURE, feature) ?? feature;
}

export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

const STATUS: Record<string, { label: string; tone: Tone }> = {
  none: { label: "No subscription", tone: "neutral" },
  trialing: { label: "Trial", tone: "info" },
  active: { label: "Active", tone: "success" },
  past_due: { label: "Past due", tone: "warning" },
  canceled: { label: "Canceled", tone: "neutral" },
  paused: { label: "Paused", tone: "danger" },
};

export function statusView(status: unknown): { label: string; tone: Tone } {
  return lookup(STATUS, status) ?? { label: String(status || "Unknown"), tone: "neutral" };
}

const STANDING: Record<string, { label: string; tone: Tone }> = {
  active: { label: "In good standing", tone: "success" },
  past_due: { label: "Past due, access continues", tone: "warning" },
  canceled: { label: "Canceled, on Hobby", tone: "neutral" },
  paused_by_cap: { label: "Paused: limit reached", tone: "danger" },
  trial_paused: { label: "Paused: trial ended", tone: "danger" },
};

export function standingView(standing: unknown): { label: string; tone: Tone } {
  return lookup(STANDING, standing) ?? { label: String(standing || "Unknown"), tone: "neutral" };
}

/** Metered work is refused: the page leads with why. */
export function paused(o: Pick<Overview, "standing" | "reason">): boolean {
  return o.reason !== null || o.standing === "paused_by_cap" || o.standing === "trial_paused";
}

/** A subscription stands that can be canceled (and is not already ending). */
export function cancellable(o: Pick<Overview, "status" | "cancel_at_period_end">): boolean {
  return (
    (o.status === "active" || o.status === "trialing" || o.status === "past_due") &&
    !o.cancel_at_period_end
  );
}

/** What choosing a plan does for this team. */
export type PlanAction =
  | { kind: "current" }
  | { kind: "sales" }
  | { kind: "downgrade" }
  | { kind: "checkout" }
  | { kind: "none" };

/**
 * What choosing `plan` does, decided by whether it is paid, whether it is bought through a
 * checkout, and the catalogue's order — never by a price (no plan has a flat one).
 */
export function planAction(plan: Plan, o: Pick<Overview, "plan">): PlanAction {
  if (plan.key === o.plan.key) return { kind: "current" };
  // Hobby is reached by canceling the paid plan, never through a checkout.
  if (!plan.paid) return o.plan.paid ? { kind: "downgrade" } : { kind: "none" };
  if (!plan.self_serve) return { kind: "sales" };
  return { kind: "checkout" };
}

/** A plan's place in the catalogue, cheapest first (`-1` when it is not listed). */
export function planRank(plan: Pick<Plan, "key">, plans: readonly Pick<Plan, "key">[]): number {
  return plans.findIndex((p) => p.key === plan.key);
}

// ── builders (spec 013) ─────────────────────────────────────────────────────

/** How often the builder heartbeat beats, and how long after the last interaction it stops. */
export const HEARTBEAT_MS = 60_000;
export const IDLE_AFTER_MS = 300_000;
/** Interactions that mark a builder as active. */
export const ACTIVITY_EVENTS = ["pointerdown", "pointermove", "keydown", "scroll"] as const;

/** Whether this tick records a minute: the tab is visible and the builder acted in the last 5 min. */
export function shouldBeat(visible: boolean, now: number, lastActive: number): boolean {
  return visible && now - lastActive < IDLE_AFTER_MS;
}

/** Whether these permissions do more than read (a builder). UI only: the server decides. */
export function isBuilderUi(permissions: readonly string[] | undefined): boolean {
  return (permissions ?? []).some((p) => !p.endsWith(":read"));
}

/** A plan's builder allowance: `Unlimited` or a count. */
export function allowanceLabel(n: number | null | undefined): string {
  return typeof n === "number" ? String(n) : "Unlimited";
}

/** Whether the team has more builders than its plan allows (advisory: nothing is blocked). */
export function overAllowance(b: Overview["builders"] | undefined): boolean {
  return !!b && typeof b.allowance === "number" && b.count > b.allowance;
}

/** What builders cost on the team's plan. */
export function builderNote(o: Pick<Overview, "rates">): string {
  const rate = o.rates?.builder_hour_micro_usd ?? 0;
  return rate > 0
    ? `Builders are billed ${hourly(rate)} per active hour, metered per minute. Viewers are free.`
    : "Builder time is free on this plan. Viewers are free on every plan.";
}

const CLOUD_NAME: Record<string, string> = {
  digitalocean: "DigitalOcean",
  aws: "AWS",
  gcp: "Google Cloud",
  azure: "Azure",
  hetzner: "Hetzner",
};

/** A cluster key as people name it: `cloud:digitalocean` → `DigitalOcean`. */
export function clusterLabel(cluster: unknown): string {
  if (typeof cluster !== "string" || !cluster) return "Cluster";
  const at = cluster.indexOf(":");
  const kind = at < 0 ? cluster : cluster.slice(0, at);
  const id = at < 0 ? "" : cluster.slice(at + 1);
  if (kind === "cloud") return lookup(CLOUD_NAME, id) ?? id;
  if (kind === "k8s") return `Kubernetes ${id}`;
  return cluster;
}

const hours = new Intl.NumberFormat("en-US", { maximumFractionDigits: 1 });

/** One cluster's line: `DigitalOcean · 2,190 node-hours · $10.00 (min $10/cluster)`. */
export function clusterLine(
  c: ClusterLine,
  rates: Pick<Rates, "cluster_minimum_minor"> | null,
): string {
  const base = `${clusterLabel(c.cluster)} · ${hours.format(c.node_minutes / 60)} node-hours · ${money(c.fee_minor)}`;
  if (!rates) return base;
  return c.fee_minor <= rates.cluster_minimum_minor
    ? `${base} (min ${wholeDollars(rates.cluster_minimum_minor)}/cluster)`
    : base;
}

/** Cents as whole dollars when they are whole: `$10`, `$3`, `$12.50`. */
export function wholeDollars(minor: number): string {
  return minor % 100 === 0 ? `$${minor / 100}` : money(minor);
}

/** A sentence from the server: capitalised, with a full stop. */
export function sentence(text: unknown): string {
  const t = typeof text === "string" ? text.trim() : "";
  if (!t) return "";
  const s = t.charAt(0).toUpperCase() + t.slice(1);
  return /[.!?]$/.test(s) ? s : `${s}.`;
}

/**
 * Where a provider's redirect may send the browser: `http(s)` or a path on this origin. Anything
 * else (a `javascript:` URL from a misbehaving provider) is refused.
 */
export function redirectTarget(url: unknown): string | null {
  if (typeof url !== "string") return null;
  const u = url.trim();
  if (/^https?:\/\/[^/\\\s]/i.test(u)) return u;
  if (u.startsWith("/") && !u.startsWith("//") && !u.includes("\\")) return u;
  return null;
}

/** `Oct 1 – Oct 31, 2026`, in the viewer's locale. */
export function period(start: string, end: string, locale?: string): string {
  const a = new Date(start);
  const b = new Date(end);
  if (Number.isNaN(a.getTime()) || Number.isNaN(b.getTime())) return "—";
  const short = new Intl.DateTimeFormat(locale, { month: "short", day: "numeric" });
  const long = new Intl.DateTimeFormat(locale, { month: "short", day: "numeric", year: "numeric" });
  return `${short.format(a)} – ${long.format(b)}`;
}
