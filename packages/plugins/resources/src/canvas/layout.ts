// The read-only canvas's layout: resources of one environment in layered columns, with edges only
// where a spec states one. Pure, run by `node --test` as it is.

/** What the canvas needs of a resource. */
export interface CanvasResource {
  id: string;
  name: string;
  kind: string;
  status: { phase: string };
  spec: Record<string, unknown>;
}

/** A column of the canvas: the kinds it holds, left to right as traffic flows. */
export interface CanvasColumn {
  id: string;
  label: string;
  kinds: string[];
}

export const COLUMNS: CanvasColumn[] = [
  { id: "workloads", label: "Apps and sites", kinds: ["zero-site", "app", "function"] },
  { id: "jobs", label: "Jobs", kinds: ["job"] },
  { id: "data", label: "Data", kinds: ["database", "volume", "bucket", "cache"] },
];
const OTHER: CanvasColumn = { id: "other", label: "Other", kinds: [] };

/** Why one resource points at another, as its spec says. */
export type EdgeWhy = "depends on" | "mounts" | "reads";

export interface CanvasEdge {
  from: string;
  to: string;
  why: EdgeWhy;
}

export interface CanvasNode {
  resource: CanvasResource;
  column: string;
  x: number;
  y: number;
}

export interface Layout {
  columns: (CanvasColumn & { x: number })[];
  nodes: CanvasNode[];
  edges: CanvasEdge[];
  width: number;
  height: number;
}

/** The size of a node and the gaps between them, in CSS pixels. */
export const SIZE = { width: 208, height: 76, gapX: 88, gapY: 20, top: 32 };

const strings = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((v): v is string => typeof v === "string") : [];

/**
 * The edges a resource's spec states, by the names of the resources they point at: `depends_on`,
 * each process's `mounts[].volume`, and `refs` (`"db.url"` reads `db`).
 */
export function statedEdges(resource: CanvasResource): { to: string; why: EdgeWhy }[] {
  const spec = resource.spec ?? {};
  const out: { to: string; why: EdgeWhy }[] = [];
  for (const name of strings(spec.depends_on)) out.push({ to: name, why: "depends on" });
  const processes = Array.isArray(spec.processes) ? spec.processes : [];
  for (const process of processes) {
    const mounts = (process as { mounts?: unknown })?.mounts;
    if (!Array.isArray(mounts)) continue;
    for (const mount of mounts) {
      const volume = (mount as { volume?: unknown })?.volume;
      if (typeof volume === "string") out.push({ to: volume, why: "mounts" });
    }
  }
  const refs = spec.refs;
  if (refs && typeof refs === "object" && !Array.isArray(refs)) {
    for (const value of Object.values(refs)) {
      if (typeof value === "string" && value.includes(".")) {
        out.push({ to: value.slice(0, value.indexOf(".")), why: "reads" });
      }
    }
  }
  return out;
}

/**
 * Resources in columns (apps and sites, jobs, data, then anything else), by name within a
 * column, and the edges between those present. A column with no resource is left out.
 */
export function layoutCanvas(resources: CanvasResource[]): Layout {
  const columnOf = (kind: string) => COLUMNS.find((c) => c.kinds.includes(kind)) ?? OTHER;
  const used = [...COLUMNS, OTHER].filter((c) =>
    resources.some((r) => columnOf(r.kind).id === c.id),
  );
  const columns = used.map((c, i) => ({ ...c, x: i * (SIZE.width + SIZE.gapX) }));
  const nodes: CanvasNode[] = [];
  let rows = 0;
  for (const column of columns) {
    const mine = resources
      .filter((r) => columnOf(r.kind).id === column.id)
      .sort((a, b) => a.name.localeCompare(b.name));
    for (const [row, resource] of mine.entries()) {
      nodes.push({
        resource,
        column: column.id,
        x: column.x,
        y: SIZE.top + row * (SIZE.height + SIZE.gapY),
      });
    }
    rows = Math.max(rows, mine.length);
  }
  const byName = new Map(resources.map((r) => [r.name, r]));
  const seen = new Set<string>();
  const edges: CanvasEdge[] = [];
  for (const resource of resources) {
    for (const { to, why } of statedEdges(resource)) {
      const target = byName.get(to);
      const key = `${resource.id}>${target?.id}>${why}`;
      if (!target || target.id === resource.id || seen.has(key)) continue;
      seen.add(key);
      edges.push({ from: resource.id, to: target.id, why });
    }
  }
  return {
    columns,
    nodes,
    edges,
    width: columns.length > 0 ? columns.length * SIZE.width + (columns.length - 1) * SIZE.gapX : 0,
    height: rows > 0 ? SIZE.top + rows * SIZE.height + (rows - 1) * SIZE.gapY : 0,
  };
}

/**
 * The path of an edge between two nodes: from the side of `from` that faces `to`, a gentle curve
 * to the facing side of `to`. Nodes in one column are joined on their right sides.
 */
export function edgePath(from: CanvasNode, to: CanvasNode): string {
  const midY = (n: CanvasNode) => n.y + SIZE.height / 2;
  if (from.x === to.x) {
    const x = from.x + SIZE.width;
    const bend = x + SIZE.gapX / 2;
    return `M ${x} ${midY(from)} C ${bend} ${midY(from)}, ${bend} ${midY(to)}, ${x} ${midY(to)}`;
  }
  const rightward = to.x > from.x;
  const x1 = rightward ? from.x + SIZE.width : from.x;
  const x2 = rightward ? to.x : to.x + SIZE.width;
  const mid = (x1 + x2) / 2;
  return `M ${x1} ${midY(from)} C ${mid} ${midY(from)}, ${mid} ${midY(to)}, ${x2} ${midY(to)}`;
}
