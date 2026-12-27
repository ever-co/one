/**
 * The map of what talks to what at one place (spec 080 decision 28): sites, then the services they
 * reach, then the databases and caches those use, drawn only from the links the scan already put on
 * the items (`routes_to`, `served_by`, `owned_by`, `part_of`). Pure: no DOM, so every rule is
 * tested on its own, with data of any shape a place may send.
 */
import { attrsOf, type Item, linksList, nameOf, roleOf, text } from "./model";

/** The map's columns, left to right. */
export const MAP_COLUMNS = [
  { id: "sites", title: "Sites" },
  { id: "services", title: "Services and containers" },
  { id: "data", title: "Databases and caches" },
] as const;

export type MapColumn = (typeof MAP_COLUMNS)[number]["id"];

/** The most things one column draws; the rest is counted. */
export const MAX_PER_COLUMN = 200;

/** One thing on the map: an item of the place, with what is drawn inside it (a stack's apps). */
export interface MapNode {
  key: string;
  item: Item;
  column: MapColumn;
  /** Services that are part of it (a stack's or a release's containers and workloads). */
  members: Item[];
}

/** A line from a thing on the left to one on the right. */
export interface MapEdge {
  from: string;
  to: string;
  /** The relation it was drawn from. */
  rel: string;
  /** The member of `from` or `to` the link really named (a stack's container), if any. */
  via: string | null;
}

export interface PlaceMap {
  columns: Record<MapColumn, MapNode[]>;
  /** How many things each column left out past `MAX_PER_COLUMN`. */
  more: Record<MapColumn, number>;
  edges: MapEdge[];
}

/** The relations the map follows; any other link (a mount, a certificate) is not a line on it. */
const MAP_RELS = new Set(["routes_to", "served_by", "owned_by", "part_of"]);
const SITE_KINDS = new Set(["site", "k8s.route"]);
const RUNS = new Set(["container", "unit", "process", "k8s.workload"]);
const HOLDS = new Set(["stack", "k8s.release"]);
const ORDER: Record<MapColumn, number> = { sites: 0, services: 1, data: 2 };

/** A text key, or nothing: a link may name anything. */
const key = (value: unknown): string | null =>
  typeof value === "string" && value.length > 0 ? value : null;

/**
 * The column of an item, or `null` when the map does not draw it (a port, a proxy, a volume).
 * `standsFor` holds the keys a `database` item stands for: the container or service that runs it
 * is drawn as that database, once.
 */
export function columnOf(item: Item, standsFor: ReadonlyMap<string, string>): MapColumn | null {
  if (item.gone_at) return null;
  if (SITE_KINDS.has(item.kind)) return "sites";
  if (item.kind === "database") return "data";
  if (HOLDS.has(item.kind)) return "services";
  if (!RUNS.has(item.kind)) return null;
  const role = roleOf(item)?.class;
  if (role === "database" || role === "cache") return standsFor.has(item.key) ? null : "data";
  if (role === "app") return "services";
  // Something that runs and that nothing classed: an app unless it came with the system.
  if (role === undefined || role === null || role === "") {
    return attrsOf(item).origin === "package" ? null : "services";
  }
  return null;
}

/** What a `database` item stands for: owner key → the database item's key. */
function databasesOf(items: Item[]): Map<string, string> {
  const out = new Map<string, string>();
  for (const item of items) {
    if (item.kind !== "database" || item.gone_at) continue;
    for (const link of linksList(item)) {
      if (link.rel === "owned_by" && !out.has(link.to)) out.set(link.to, item.key);
    }
  }
  return out;
}

/** An item's name for people, or its key when its name cannot be read. */
function nameAt(item: Item): string {
  try {
    return nameOf(item);
  } catch {
    return text(item.key);
  }
}

const byName = (a: MapNode, b: MapNode) =>
  nameAt(a.item).localeCompare(nameAt(b.item)) || a.key.localeCompare(b.key);

/**
 * The map of `items` (one place's). One pass over the items and their links: a place of 5,000
 * items maps in a few milliseconds. Links to keys the place does not list, to the item itself, or
 * of a shape no rule expects are left out; an item whose fields cannot be read is left out too.
 */
export function mapOf(items: Item[]): PlaceMap {
  const present = items.filter((i) => {
    try {
      return typeof i.key === "string" && !i.gone_at;
    } catch {
      return false;
    }
  });
  const byKey = new Map<string, Item>();
  for (const item of present) if (!byKey.has(item.key)) byKey.set(item.key, item);
  const standsFor = databasesOf(present);
  const column = new Map<string, MapColumn>();
  for (const item of byKey.values()) {
    try {
      const c = columnOf(item, standsFor);
      if (c) column.set(item.key, c);
    } catch {
      // A shape no rule expects: not drawn.
    }
  }

  // A service that is part of another (a stack's container) is drawn inside it.
  const parent = new Map<string, string>();
  for (const [k, c] of column) {
    if (c !== "services" || HOLDS.has(byKey.get(k)?.kind ?? "")) continue;
    for (const link of safeLinks(byKey.get(k))) {
      const to = key(link.to);
      if (link.rel === "part_of" && to && to !== k && column.get(to) === "services") {
        if (HOLDS.has(byKey.get(to)?.kind ?? "")) {
          parent.set(k, to);
          break;
        }
      }
    }
  }

  /** The node a key is drawn as: itself, its holder, the database it runs, what holds a port. */
  const resolve = (k: string, depth = 0): { node: string; via: string | null } | null => {
    if (depth > 4) return null;
    const holder = parent.get(k);
    if (holder) return { node: holder, via: k };
    if (column.has(k)) return { node: k, via: null };
    const database = standsFor.get(k);
    if (database && column.has(database)) return { node: database, via: null };
    const item = byKey.get(k);
    if (item?.kind === "listener") {
      const owner = safeLinks(item).find((l) => l.rel === "owned_by");
      const to = key(owner?.to);
      if (to && to !== k) return resolve(to, depth + 1);
    }
    return null;
  };

  const edges = new Map<string, MapEdge>();
  for (const item of byKey.values()) {
    for (const link of safeLinks(item)) {
      const to = key(link.to);
      if (!MAP_RELS.has(link.rel) || !to || to === item.key || !byKey.has(to)) continue;
      const a = resolve(item.key);
      const b = resolve(to);
      if (!a || !b || a.node === b.node) continue;
      const ca = column.get(a.node) as MapColumn;
      const cb = column.get(b.node) as MapColumn;
      if (ORDER[ca] === ORDER[cb]) continue;
      const [left, right] = ORDER[ca] < ORDER[cb] ? [a, b] : [b, a];
      const id = `${left.node}\u0000${right.node}`;
      if (!edges.has(id)) {
        edges.set(id, {
          from: left.node,
          to: right.node,
          rel: link.rel,
          via: left.via ?? right.via,
        });
      }
    }
  }

  const columns: Record<MapColumn, MapNode[]> = { sites: [], services: [], data: [] };
  for (const [k, c] of column) {
    if (parent.has(k)) continue;
    const item = byKey.get(k) as Item;
    const members = [...parent.entries()]
      .filter(([, holder]) => holder === k)
      .map(([member]) => byKey.get(member) as Item)
      .sort((x, y) => nameAt(x).localeCompare(nameAt(y)));
    columns[c].push({ key: k, item, column: c, members });
  }
  const more: Record<MapColumn, number> = { sites: 0, services: 0, data: 0 };
  for (const c of Object.keys(columns) as MapColumn[]) {
    columns[c].sort(byName);
    if (columns[c].length > MAX_PER_COLUMN) {
      more[c] = columns[c].length - MAX_PER_COLUMN;
      columns[c] = columns[c].slice(0, MAX_PER_COLUMN);
    }
  }
  const drawn = new Set(Object.values(columns).flatMap((list) => list.map((n) => n.key)));
  return {
    columns,
    more,
    edges: [...edges.values()].filter((e) => drawn.has(e.from) && drawn.has(e.to)),
  };
}

/** An item's links, or none when they cannot be read. */
function safeLinks(item: Item | undefined): { rel: string; to: string }[] {
  if (!item) return [];
  try {
    return linksList(item);
  } catch {
    return [];
  }
}

/** One thing a node is connected to, and which way. */
export interface Neighbour {
  key: string;
  direction: "in" | "out";
  via: string | null;
}

/** The things a node is connected to, either way, with the way. */
export function neighbours(map: PlaceMap, node: string): Neighbour[] {
  return map.edges.flatMap((e): Neighbour[] =>
    e.from === node
      ? [{ key: e.to, direction: "out", via: e.via }]
      : e.to === node
        ? [{ key: e.from, direction: "in", via: e.via }]
        : [],
  );
}

/**
 * Everything on a path through `node`: what reaches it from the left and what it reaches on the
 * right, transitively (a site → its service → that service's database). What the map lights up.
 */
export function pathThrough(map: PlaceMap, node: string): Set<string> {
  const on = new Set([node]);
  const walk = (from: string, direction: "in" | "out") => {
    for (const e of map.edges) {
      const next =
        direction === "out" ? (e.from === from ? e.to : null) : e.to === from ? e.from : null;
      if (next && !on.has(next)) {
        on.add(next);
        walk(next, direction);
      }
    }
  };
  walk(node, "out");
  walk(node, "in");
  return on;
}

/** A node's connections in words: "To shop (via shop-app-1)", "From shop.example.com". */
export function connectionWords(map: PlaceMap, node: string): string[] {
  const nodes = new Map(
    Object.values(map.columns)
      .flat()
      .map((n) => [n.key, n]),
  );
  const nameOfKey = (key: string) => {
    const other = nodes.get(key);
    return other ? nameAt(other.item) : text(key);
  };
  // What reaches it first, then what it reaches; each by name.
  const sorted = neighbours(map, node).sort(
    (a, b) =>
      (a.direction === b.direction ? 0 : a.direction === "in" ? -1 : 1) ||
      nameOfKey(a.key).localeCompare(nameOfKey(b.key)),
  );
  return sorted.map((n) => {
    const other = nodes.get(n.key);
    const name = nameOfKey(n.key);
    const viaItem = n.via
      ? (other?.members.find((m) => m.key === n.via) ??
        Object.values(map.columns)
          .flat()
          .flatMap((x) => x.members)
          .find((m) => m.key === n.via))
      : undefined;
    const via = viaItem && viaItem.key !== n.key ? ` (via ${nameAt(viaItem)})` : "";
    return `${n.direction === "out" ? "To" : "From"} ${name}${via}`;
  });
}
