/** The opt-in simulator uses integer strings for every monetary field. */
export interface MachineSize {
  id: string;
  vcpu: number;
  memoryGiB: number;
  diskGiB: number;
  nanoUsdPerSecond: string;
}

export interface Catalog {
  enabled: boolean;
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
  items: (Rental & { startedAt: string; heldNanoUsd: string })[];
}

export interface Quote {
  mode: string;
  quoteId: string;
  rateVersion: string;
  currency: string;
  expiresAt: string;
  nanoUsdPerSecond: string;
  totalNanoUsd: string;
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

/** Stopped VMs have a separate recovery window. An early stop supersedes the initial deadline. */
export function timeBoundary(row: Rental) {
  if (row.state === "stopped" && row.recoverUntil)
    return { label: "Recover until", at: row.recoverUntil, active: true };
  if (row.endedAt) return { label: "Ended", at: row.endedAt, active: false };
  if (row.deadline) return { label: "Until", at: row.deadline, active: true };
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
  return {
    totals: [
      { label: "Accrued", value: usd(usage.accruedNanoUsd) },
      { label: "Held", value: usd(usage.heldNanoUsd) },
      { label: "Available", value: usd(usage.availableNanoUsd) },
    ],
    limit: usd(usage.limitNanoUsd),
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
  if (row.kind === "vm" && row.state === "ready") return "stop";
  if (row.kind === "runner" && row.state === "running") return "cancel";
}
