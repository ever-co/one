import { describe, expect, it } from "vitest";
import { connectionWords, MAX_PER_COLUMN, mapOf, pathThrough } from "./map";
import type { Item } from "./model";
import { hostileItems, item, NO_STRING } from "./test/hostile";
import fixture from "./test/small-server.json";

const good = fixture.items as Item[];
const keys = (nodes: { key: string }[]) => nodes.map((n) => n.key);

describe("the map of a place", () => {
  it("draws sites → services → databases and caches from the scan's links", () => {
    const map = mapOf(good);
    expect(keys(map.columns.sites)).toEqual(["site:nginx/shop.example.com/443"]);
    // The stack holds its app; the proxy, ports, volumes and certificates are not drawn.
    expect(keys(map.columns.services)).toEqual(["unit:backup.service", "stack:shop"]);
    const stack = map.columns.services.find((n) => n.key === "stack:shop");
    expect(stack?.members.map((m) => m.key)).toEqual(["container:shop-app-1"]);
    // The database item stands for the container that runs it; the cache stands for itself.
    expect(keys(map.columns.data)).toEqual(["container:shop-cache-1", "database:shop-db-1"]);
    const edges = map.edges.map((e) => [e.from, e.to, e.via]);
    expect(edges).toContainEqual([
      "site:nginx/shop.example.com/443",
      "stack:shop",
      "container:shop-app-1",
    ]);
    expect(edges).toContainEqual(["stack:shop", "database:shop-db-1", null]);
    expect(edges).toContainEqual(["stack:shop", "container:shop-cache-1", null]);
    // One line per pair, however many links (the site names the port and the container).
    expect(map.edges).toHaveLength(3);
  });

  it("follows a path through a thing both ways, and says each connection in words", () => {
    const map = mapOf(good);
    expect([...pathThrough(map, "site:nginx/shop.example.com/443")].sort()).toEqual([
      "container:shop-cache-1",
      "database:shop-db-1",
      "site:nginx/shop.example.com/443",
      "stack:shop",
    ]);
    // A database lights its service and the site in front of it, not the other database.
    expect(pathThrough(map, "database:shop-db-1").has("container:shop-cache-1")).toBe(false);
    expect(pathThrough(map, "unit:backup.service")).toEqual(new Set(["unit:backup.service"]));
    expect(connectionWords(map, "stack:shop")).toEqual([
      "From shop.example.com (via shop-app-1)",
      "To shop-cache-1",
      "To shop-db-1",
    ]);
  });

  it("reads routes the other way round (served_by) and a cluster's route → workload → database", () => {
    const map = mapOf([
      item("k8s.route:shop/web", { name: "web" }),
      item("k8s.release:shop/shop", { name: "shop" }),
      item("k8s.workload:shop/deployment/api", {
        name: "api",
        links: [
          { rel: "served_by", to: "k8s.route:shop/web" },
          { rel: "part_of", to: "k8s.release:shop/shop" },
        ],
      }),
      item("k8s.workload:shop/statefulset/pg", {
        name: "pg",
        role: { class: "database", product: "postgres", version: "16", confidence: 90 },
        links: [{ rel: "part_of", to: "k8s.release:shop/shop" }],
      }),
      item("database:postgres/k8s.workload:shop/statefulset/pg", {
        name: "pg",
        links: [{ rel: "owned_by", to: "k8s.workload:shop/statefulset/pg" }],
      }),
    ]);
    expect(keys(map.columns.services)).toEqual(["k8s.release:shop/shop"]);
    expect(map.edges.map((e) => [e.from, e.to])).toEqual([
      ["k8s.route:shop/web", "k8s.release:shop/shop"],
      ["k8s.release:shop/shop", "database:postgres/k8s.workload:shop/statefulset/pg"],
    ]);
  });

  it("draws only what is there: gone things and links to missing keys are left out", () => {
    const withGone = good.map((i) =>
      i.key === "container:shop-cache-1" ? { ...i, gone_at: "2026-11-13T12:00:00Z" } : i,
    );
    const map = mapOf(withGone);
    expect(keys(map.columns.data)).toEqual(["database:shop-db-1"]);
    expect(map.edges.some((e) => e.to === "container:shop-cache-1")).toBe(false);
  });

  it("maps a hostile place without throwing, and draws its odd links as nothing", () => {
    const all = [...good, ...hostileItems()];
    const map = mapOf(all);
    // Control: the good place's lines are all there.
    expect(map.edges).toHaveLength(3);
    for (const e of map.edges) {
      expect(typeof e.from).toBe("string");
      expect(typeof e.to).toBe("string");
    }
    // A link of an unreadable shape, to itself, or to a key nobody lists draws no line.
    const loops = mapOf([
      item("container:loops", {
        role: { class: "app", product: null, version: null, confidence: 40 },
        links: [
          { rel: "routes_to", to: "container:loops" },
          { rel: "routes_to", to: "container:nowhere" },
          { rel: NO_STRING, to: 5 },
          null,
          "routes_to",
        ],
      }),
      item("site:x", { links: { rel: "routes_to", to: "container:loops" } }),
      item("site:y", { links: [{ rel: "toString", to: "container:loops" }] }),
    ]);
    expect(loops.edges).toEqual([]);
    expect(keys(loops.columns.services)).toEqual(["container:loops"]);
    expect(keys(loops.columns.sites)).toEqual(["site:x", "site:y"]);
  });

  it("leaves out an item whose fields cannot be read, and keeps the rest", () => {
    const broken = item("container:broken", {
      role: { class: "app", product: null, version: null, confidence: 40 },
    });
    Object.defineProperty(broken, "links", {
      get() {
        throw new Error("a shape nobody expected");
      },
    });
    const map = mapOf([...good, broken]);
    expect(map.edges).toHaveLength(3);
  });

  it("draws at most a bounded number of things per column and counts the rest", () => {
    const many = Array.from({ length: MAX_PER_COLUMN + 5 }, (_, n) =>
      item(`site:s${String(n).padStart(4, "0")}`),
    );
    const map = mapOf(many);
    expect(map.columns.sites).toHaveLength(MAX_PER_COLUMN);
    expect(map.more.sites).toBe(5);
  });
});
