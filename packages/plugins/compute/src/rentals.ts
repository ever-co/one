/** The opt-in simulator uses integer strings for every monetary field. */
export interface MachineSize {
  id: string;
  vcpu: number;
  memoryGiB: number;
  diskGiB: number;
  nanoUsdPerSecond: string;
}

interface AgentLimits {
  scope: "workspace-account";
  perOrderNanoUsd: string;
  budgetNanoUsd: string;
  maxConcurrent: number;
  maxSeconds: number;
}

interface Delivery {
  queuedDelivery?: boolean;
  placementWindowSeconds?: number;
}

export interface Catalog extends Delivery {
  enabled: boolean;
  agentApprovalRequired?: boolean;
  agentLimits?: AgentLimits;
  mode: string;
  region: string;
  imageId: string;
  currency: string;
  sizes: MachineSize[];
  snapshotNanoUsdPerGiBSecond: string;
}

export interface Rental {
  id: string;
  kind: "vm" | "runner" | "snapshot";
  state: string;
  operationId: string;
  seconds: number;
  size?: string;
  sourceId?: string;
  repository?: string;
  gib?: number;
  billedSeconds: number;
  accruedNanoUsd: string;
  heldNanoUsd?: string;
  releasedNanoUsd?: string;
  queuedAt?: string;
  placementDeadline?: string;
  startedAt?: string;
  deadline?: string | null;
  endedAt?: string;
  recoverUntil?: string;
}

interface UsagePeriod {
  /** Calendar month in UTC (YYYY-MM). */
  month: string;
  accruedNanoUsd: string;
  vmNanoUsd: string;
  runnerNanoUsd: string;
  snapshotNanoUsd: string;
  openingRemainderNanoUsd: string;
  wholeCents: string;
  remainderNanoUsd: string;
}

/** Latest interval first. Starting a VM again reuses its resource ID but changes operationId. */
export interface Usage {
  mode: string;
  currency: string;
  asOf: string;
  limitNanoUsd: string;
  accruedNanoUsd: string;
  heldNanoUsd: string;
  availableNanoUsd: string;
  periods?: UsagePeriod[];
  agentBudget?: {
    limits: AgentLimits;
    active: number;
    committedNanoUsd: string;
    availableNanoUsd: string;
  };
  items: (Rental & { heldNanoUsd: string })[];
}

export interface Quote extends Delivery {
  mode: string;
  quoteId: string;
  rateVersion: string;
  currency: string;
  expiresAt: string;
  nanoUsdPerSecond: string;
  totalNanoUsd: string;
}

interface ApprovalQuote extends Quote {
  agentLimits?: AgentLimits;
  operation: "create" | "start" | "restore" | "runner" | "snapshot";
  approval: "pending" | "approved";
  requester: { kind: "key" | "assistant" | "workflow"; accountId: string };
  intent: {
    kind: Rental["kind"];
    region: string;
    seconds: number;
    operation?: "start" | "restore";
    sourceId?: string;
    imageId?: string;
    size?: string;
    repository?: string;
    jobRef?: string;
    gib?: number;
  };
}

export interface ApprovalList {
  mode: string;
  items: ApprovalQuote[];
  queued?: (ApprovalQuote & { operationId: string; placementDeadline: string })[];
}

export const base = "/v1/compute";
export const paths = { vm: "rentals", runner: "runners", snapshot: "snapshots" } as const;

export type Order =
  | { action: "vm" | "runner"; source?: never }
  | { action: "start" | "restore" | "snapshot"; source: Rental };

export interface Options {
  size: string;
  seconds: number;
  repository: string;
  jobRef: string;
  gib: number;
}

export function simulationEnabled(catalog: Catalog): boolean {
  return catalog.enabled === true && catalog.mode === "simulation" && catalog.currency === "USD";
}

export function canCommit(catalog: Catalog, manage: boolean, spend: boolean) {
  return manage && (catalog.agentLimits === undefined || spend);
}

/** Older installations deliver immediately and omit both fields. */
export function deliverySummary(terms: Delivery) {
  const { queuedDelivery, placementWindowSeconds: seconds } = terms;
  if ((queuedDelivery === undefined || queuedDelivery === false) && seconds === undefined)
    return undefined;
  if (queuedDelivery !== true || !seconds || !Number.isSafeInteger(seconds) || seconds < 1)
    throw new Error("Invalid placement window");
  return `Queued delivery · ${seconds} s placement window. Placing the order holds simulated credit. Usage starts on delivery.`;
}

export function currentDelivery(catalog: Catalog, description?: string) {
  try {
    return deliverySummary(catalog) === description;
  } catch {
    return false;
  }
}

export function approvalsEnabled(
  catalog: Catalog,
  manage: boolean,
  viaApiKey?: boolean,
  spend = false,
) {
  return (
    simulationEnabled(catalog) &&
    catalog.agentApprovalRequired === true &&
    canCommit(catalog, manage, spend) &&
    viaApiKey === false
  );
}

function required(value: string | undefined) {
  if (typeof value !== "string" || !value.trim()) throw new Error("Missing quote detail");
  return value;
}

/** Describe the actual bound operation, never arbitrary fields from an agent. */
function approvalIntent({ operation, intent }: ApprovalQuote) {
  const { kind, size, sourceId } = intent;
  if (operation === "create" && kind === "vm" && !intent.operation)
    return `Create VM · ${required(size)} · image ${required(intent.imageId)}`;
  if (operation === "start" && kind === "vm" && intent.operation === operation)
    return `Start VM ${required(sourceId)} · ${required(size)}`;
  if (operation === "restore" && kind === "vm" && intent.operation === operation)
    return `Restore snapshot ${required(sourceId)} as VM · ${required(size)}`;
  if (operation === "runner" && kind === "runner")
    return `Run CI job · ${required(intent.repository)} · ${required(intent.jobRef)} · ${required(size)}`;
  if (
    operation === "snapshot" &&
    kind === "snapshot" &&
    intent.gib &&
    Number.isSafeInteger(intent.gib) &&
    intent.gib > 0
  )
    return `Snapshot VM ${required(sourceId)} · up to ${intent.gib} GiB`;
  throw new Error("Unknown simulation request");
}

function limitSummary(limits: AgentLimits) {
  if (
    limits?.scope !== "workspace-account" ||
    !/^[1-9]\d{0,11}$/.test(required(limits.budgetNanoUsd)) ||
    !/^[1-9]\d{0,11}$/.test(required(limits.perOrderNanoUsd)) ||
    BigInt(limits.budgetNanoUsd) > 100_000_000_000n ||
    BigInt(limits.perOrderNanoUsd) > BigInt(limits.budgetNanoUsd) ||
    !Number.isSafeInteger(limits.maxConcurrent) ||
    limits.maxConcurrent < 1 ||
    limits.maxConcurrent > 256 ||
    !Number.isSafeInteger(limits.maxSeconds) ||
    limits.maxSeconds < 1 ||
    limits.maxSeconds > 2_678_400
  )
    throw new Error("Invalid simulation limits");
  return `${usd(limits.budgetNanoUsd)} across this account’s keys · ${usd(limits.perOrderNanoUsd)} per order · ${limits.maxConcurrent} active at once · ${limits.maxSeconds} s maximum`;
}

export function approvalRows(queue: ApprovalList) {
  if (
    queue.mode !== "simulation" ||
    !Array.isArray(queue.items) ||
    (queue.queued !== undefined && !Array.isArray(queue.queued))
  )
    throw new Error("Invalid simulation queue");
  const seen = new Set<string>();
  const orders = (queue.queued ?? []).map((quote) => {
    if (
      quote.approval !== "approved" ||
      quote.queuedDelivery !== true ||
      !timestamp(quote.placementDeadline)
    )
      throw new Error("Invalid queued approval");
    return {
      quote,
      placement: {
        operationId: required(quote.operationId),
        deadline: quote.placementDeadline,
      },
    };
  });
  const unused = queue.items.map((quote) => ({ quote, placement: undefined }));
  return [...orders, ...unused].map(({ quote, placement }) => {
    const { requester, intent, approval, totalNanoUsd, nanoUsdPerSecond } = quote;
    if (
      seen.has(quote.quoteId) ||
      quote.mode !== "simulation" ||
      quote.currency !== "USD" ||
      !["pending", "approved"].includes(approval) ||
      !["key", "assistant", "workflow"].includes(requester.kind) ||
      !Number.isSafeInteger(intent.seconds) ||
      intent.seconds < 1 ||
      !Number.isFinite(Date.parse(quote.expiresAt)) ||
      !/^\d+$/.test(required(totalNanoUsd)) ||
      !/^\d+$/.test(required(nanoUsdPerSecond))
    )
      throw new Error("Invalid simulation quote");
    const delivery = deliverySummary(quote);
    seen.add(quote.quoteId);
    return {
      quoteId: required(quote.quoteId),
      ...(placement ? { placement } : {}),
      approval,
      requester: `${requester.kind === "key" ? "API key" : requester.kind} · account ${required(requester.accountId)}`,
      operation: approvalIntent(quote),
      terms: `${required(intent.region)} · ${intent.seconds} s · ${usd(nanoUsdPerSecond)}/s · ${required(quote.rateVersion)}`,
      expiresAt: quote.expiresAt,
      totalNanoUsd,
      maximum: usd(totalNanoUsd),
      ...(delivery ? { delivery } : {}),
      ...(quote.agentLimits === undefined ? {} : { limits: limitSummary(quote.agentLimits) }),
    };
  });
}

export type ApprovalRow = ReturnType<typeof approvalRows>[number];

export function decisionRequest(
  row: ApprovalRow,
  decision: "approve" | "reject" | "withdraw",
  latest: ApprovalRow[] | null | undefined,
  now: number,
  catalog?: Catalog,
) {
  const current = latest?.find((item) => item.quoteId === row.quoteId);
  if (
    !current ||
    current.approval !== row.approval ||
    current.totalNanoUsd !== row.totalNanoUsd ||
    current.requester !== row.requester ||
    current.operation !== row.operation ||
    current.terms !== row.terms ||
    current.delivery !== row.delivery ||
    current.placement?.operationId !== row.placement?.operationId ||
    current.placement?.deadline !== row.placement?.deadline ||
    (decision === "approve" && catalog && !currentDelivery(catalog, row.delivery)) ||
    current.limits !== row.limits ||
    current.expiresAt !== row.expiresAt
  )
    throw new Error("The queue changed. Review the current quote.");
  // An accepted order is governed by the assignment receipt. Its quote
  // expiry and the local clock cannot decide whether credit was released.
  if (
    (decision === "withdraw") !== !!row.placement ||
    (!row.placement && Date.parse(row.expiresAt) <= now) ||
    (decision === "approve" && row.approval !== "pending") ||
    (decision === "withdraw" && row.approval !== "approved")
  )
    throw new Error("This quote is no longer available for that decision.");
  return {
    path: `${base}/rentals/quotes/${encodeURIComponent(row.quoteId)}/decide`,
    body: {
      decision,
      maxNanoUsd: row.totalNanoUsd,
      ...(row.placement ? { operationId: row.placement.operationId } : {}),
    },
  };
}

function timestamp(at?: string | null) {
  return at && Number.isFinite(Date.parse(at)) ? at : undefined;
}

/** Stopped VMs have a separate recovery window. An early stop supersedes the initial deadline. */
export function timeBoundary(row: Rental) {
  // Only the server can settle an overdue request. Keep polling until it does.
  if (row.state === "queued")
    return { label: "Placement deadline", at: timestamp(row.placementDeadline), active: true };
  if (row.state === "stopped" && row.recoverUntil)
    return { label: "Recover until", at: timestamp(row.recoverUntil), active: true };
  if (row.endedAt) return { label: "Ended", at: timestamp(row.endedAt), active: false };
  if (row.deadline) return { label: "Until", at: timestamp(row.deadline), active: true };
}

/** A queued or undelivered interval has no start time or usage deadline. */
export function intervalDates(row: Rental) {
  const dates: { label: string; at: string }[] = [];
  function add(label: string, value?: string | null) {
    const at = timestamp(value);
    if (at) dates.push({ label, at });
  }
  add("Queued", row.queuedAt);
  add("Started", row.startedAt);
  if (row.endedAt) add("Ended", row.endedAt);
  else if (row.state === "queued") add("Placement deadline", row.placementDeadline);
  else add("Until", row.deadline);
  return dates;
}

export function pendingUsage(row: Rental) {
  if (row.state === "queued")
    return {
      label: "Waiting for delivery",
      detail: row.heldNanoUsd && `Held ${usd(row.heldNanoUsd)}`,
    };
  if (row.queuedAt && !row.startedAt && (row.state === "failed" || row.state === "cancelled"))
    return {
      label: row.state === "failed" ? "Delivery failed" : "Cancelled before delivery",
      detail: row.releasedNanoUsd && `Released ${usd(row.releasedNanoUsd)}`,
    };
}

/** Retain all nine decimal places when needed, even for a single second of storage. */
export function usd(nano: string, units = 1): string {
  const digits = (BigInt(nano) * BigInt(units)).toString().padStart(10, "0");
  const fraction = digits.slice(-9).replace(/0+$/, "").padEnd(2, "0");
  return `$${digits.slice(0, -9)}.${fraction}`;
}

/** The resource lists omit earlier intervals. Only the server can report the team's totals. */
export function usageView(usage: Usage | null) {
  if (usage?.mode !== "simulation" || usage.currency !== "USD") return null;
  const budget = usage.agentBudget;
  return {
    totals: [
      { label: "Accrued", value: usd(usage.accruedNanoUsd) },
      { label: "Held", value: usd(usage.heldNanoUsd) },
      { label: "Available", value: usd(usage.availableNanoUsd) },
    ],
    limit: usd(usage.limitNanoUsd),
    ...(budget
      ? {
          agentBudget: {
            limits: limitSummary(budget.limits),
            available: usd(budget.availableNanoUsd),
            active: budget.active,
            committed: usd(budget.committedNanoUsd),
          },
        }
      : {}),
    asOf: usage.asOf,
    // The server splits intervals at UTC boundaries. Its accrued total excludes the prior carry.
    periods: (usage.periods ?? []).map((period) => ({
      month: period.month,
      vm: usd(period.vmNanoUsd),
      runner: usd(period.runnerNanoUsd),
      snapshot: usd(period.snapshotNanoUsd),
      total: usd(period.accruedNanoUsd),
      remainder: usd(period.remainderNanoUsd),
    })),
    intervals: usage.items,
  };
}

export function maxSeconds(order: Order): number {
  return order.action === "runner" ? 21_600 : 2_678_400;
}

export function machineSizes(order: Order, sizes: MachineSize[]): MachineSize[] {
  if (order.action === "start") return sizes.filter((s) => s.id === order.source.size);
  if (order.action === "restore") {
    const disk = sizes.find((s) => s.id === order.source.size)?.diskGiB;
    return sizes.filter((s) => s.diskGiB >= (disk ?? 0));
  }
  return sizes;
}

/** Explicit field lists prevent mixing source references, images or CI inputs across kinds. */
export function quoteBody(catalog: Catalog, order: Order, form: Options) {
  const common = { region: catalog.region, seconds: form.seconds };
  switch (order.action) {
    case "vm":
      return { ...common, kind: "vm", size: form.size, imageId: catalog.imageId };
    case "runner":
      return {
        ...common,
        kind: "runner",
        size: form.size,
        repository: form.repository.trim(),
        jobRef: form.jobRef.trim(),
      };
    case "snapshot":
      return { ...common, kind: "snapshot", sourceId: order.source.id, gib: form.gib };
    case "start":
    case "restore":
      return {
        ...common,
        kind: "vm",
        operation: order.action,
        sourceId: order.source.id,
        size: form.size,
      };
  }
}

export function resourcePath(row: Rental): string {
  return `${base}/${paths[row.kind]}/${encodeURIComponent(row.id)}`;
}

/** Keep this exact request, including the key and maximum, across retries. */
export function commitRequest(order: Order, quote: Quote, requestKey: string) {
  const path =
    order.action === "start" || order.action === "restore"
      ? `${resourcePath(order.source)}/${order.action}`
      : `${base}/${paths[order.action]}`;
  return { path, body: { quoteId: quote.quoteId, requestKey, maxNanoUsd: quote.totalNanoUsd } };
}

export function availableOrders(source: Rental): Order[] {
  if (source.kind === "snapshot" && source.state === "ready")
    return [{ action: "restore", source }];
  if (source.kind !== "vm") return [];
  if (source.state === "ready") return [{ action: "snapshot", source }];
  if (source.state === "stopped")
    return [
      { action: "start", source },
      { action: "snapshot", source },
    ];
  return [];
}

export function stopAction(row: Rental): "stop" | "cancel" | undefined {
  if (row.kind === "vm" && (row.state === "ready" || row.state === "queued")) return "stop";
  if (row.kind === "runner" && (row.state === "running" || row.state === "queued")) return "cancel";
}
