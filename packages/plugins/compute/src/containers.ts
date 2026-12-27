// The server page's Containers section (spec 026 / H05, A-H05-17): what `GET
// /v1/compute/servers/:id/inventory` answers, as the section shows it. Pure, so `node --test`
// covers it.

export type Tone = "success" | "warning" | "danger" | "neutral";

/** One item of the agent's scan (H59): a container, stack, volume or network. */
export interface InventoryItem {
  key: string;
  name: string;
  state: string;
  /** One's own (labelled `ever.managed=true`); everything else the agent never touches. */
  managed: boolean;
  attrs: Record<string, unknown>;
}

/** One image the engine holds (H05 `images.list`). */
export interface InventoryImage {
  id: string;
  references: string[];
  created_s: number;
  size_bytes: number;
  used_by: string[];
  /** A keep set or a running process keeps it: the prune leaves it. */
  kept: boolean;
  /** An apply named it: the node's own. */
  managed: boolean;
}

export interface ServerInventory {
  server: string;
  /** Null (as the lists): the agent was built without the scanner. */
  scanned_at_ms: number | null;
  truncated: boolean;
  containers: InventoryItem[] | null;
  stacks: InventoryItem[] | null;
  volumes: InventoryItem[] | null;
  networks: InventoryItem[] | null;
  /** Null: the agent is older than `images.list`. */
  images: InventoryImage[] | null;
}

export interface ContainerRow {
  key: string;
  name: string;
  image: string;
  state: { label: string; tone: Tone };
  health: string | null;
  /** Whose it is: `shop / web` for One's (resource / process), else null. */
  owner: string | null;
}

const states: Record<string, { label: string; tone: Tone }> = {
  running: { label: "Running", tone: "success" },
  stopped: { label: "Stopped", tone: "neutral" },
  failed: { label: "Failed", tone: "danger" },
};

const text = (v: unknown): string | null => (typeof v === "string" && v !== "" ? v : null);

/** One container as a row. */
export function containerRow(item: InventoryItem): ContainerRow {
  const labels = (item.attrs.labels ?? {}) as Record<string, unknown>;
  const resource = text(labels["ever.resource"]);
  const process = text(labels["ever.process"]);
  return {
    key: item.key,
    name: item.name,
    image: text(item.attrs.image) ?? "—",
    state: states[item.state] ?? { label: "Unknown", tone: "neutral" },
    health: text(item.attrs.health),
    owner: item.managed ? [resource, process].filter(Boolean).join(" / ") || "One" : null,
  };
}

/** The containers split: One's own first, then the host's others (the orphans report). */
export function containerGroups(inv: Pick<ServerInventory, "containers">): {
  ours: ContainerRow[];
  others: ContainerRow[];
} {
  const rows = (inv.containers ?? []).map(containerRow);
  const byName = (a: ContainerRow, b: ContainerRow) => a.name.localeCompare(b.name);
  return {
    ours: rows.filter((r) => r.owner !== null).sort(byName),
    others: rows.filter((r) => r.owner === null).sort(byName),
  };
}

/** `3 volumes (1 One's), 2 networks (2 One's)`. */
export function partsText(inv: Pick<ServerInventory, "volumes" | "networks">): string {
  const count = (items: InventoryItem[] | null, one: string, many: string) => {
    const all = items ?? [];
    const ours = all.filter((i) => i.managed).length;
    return `${all.length} ${all.length === 1 ? one : many} (${ours} One's)`;
  };
  return `${count(inv.volumes, "volume", "volumes")}, ${count(inv.networks, "network", "networks")}`;
}

/** `512 MB`, `1.4 GB` (decimal, as engines print sizes). */
export function bytesText(bytes: number): string {
  if (bytes <= 0) return "—";
  const units = ["B", "kB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return `${unit === 0 ? value : Number(value.toFixed(value < 10 ? 1 : 0))} ${units[unit]}`;
}

export interface ImageRow {
  id: string;
  reference: string;
  /** How many more references the image has. */
  more: number;
  size: string;
  usedBy: string;
  kept: boolean;
  managed: boolean;
}

/** The images, newest first as the agent sends them. */
export function imageRows(images: InventoryImage[]): ImageRow[] {
  return images.map((i) => ({
    id: i.id,
    reference: i.references[0] ?? i.id,
    more: Math.max(i.references.length - 1, 0),
    size: bytesText(i.size_bytes),
    usedBy: i.used_by.length > 0 ? i.used_by.join(", ") : "Unused",
    kept: i.kept,
    managed: i.managed,
  }));
}

/**
 * What the images add up to, and what the prune may remove: One's images nothing keeps (the
 * prune never removes an image One did not pull).
 */
export function imageSummary(images: InventoryImage[]): string {
  const total = images.reduce((n, i) => n + i.size_bytes, 0);
  const prunable = images.filter((i) => i.managed && !i.kept && i.used_by.length === 0);
  const freed = prunable.reduce((n, i) => n + i.size_bytes, 0);
  const head = `${images.length} ${images.length === 1 ? "image" : "images"}, ${bytesText(total)}`;
  return prunable.length === 0
    ? `${head}. The prune would remove none.`
    : `${head}. The prune may remove ${prunable.length} of One's (${bytesText(freed)}).`;
}
