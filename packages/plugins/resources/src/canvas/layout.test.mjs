// Runs with `node --test` (no test framework): Node strips the types of `layout.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { edgePath, layoutCanvas, SIZE, statedEdges } from "./layout.ts";

const r = (name, kind, spec = {}) => ({
  id: `res_${name}`,
  name,
  kind,
  status: { phase: "ready" },
  spec,
});

test("a spec states its edges: depends_on, mounts and refs", () => {
  const web = r("web", "app", {
    depends_on: ["api"],
    processes: [{ name: "web", mounts: [{ volume: "uploads", path: "/srv" }] }, { name: "x" }],
    refs: { DATABASE_URL: "db.url", NOT_A_REF: "plain" },
  });
  assert.deepEqual(statedEdges(web), [
    { to: "api", why: "depends on" },
    { to: "uploads", why: "mounts" },
    { to: "db", why: "reads" },
  ]);
  assert.deepEqual(statedEdges(r("db", "database")), []);
  assert.deepEqual(statedEdges(r("odd", "app", { depends_on: "api", processes: "no" })), []);
});

test("resources sit in columns by kind, by name, and only stated edges between present ones", () => {
  const layout = layoutCanvas([
    r("web", "app", { depends_on: ["missing"], refs: { A: "db.url", B: "db.host" } }),
    r("api", "app", { processes: [{ mounts: [{ volume: "uploads", path: "/a" }] }] }),
    r("db", "database"),
    r("uploads", "volume"),
    r("nightly", "job", { depends_on: ["api"] }),
    r("thing", "queue"),
  ]);
  assert.deepEqual(
    layout.columns.map((c) => [c.id, c.x]),
    [
      ["workloads", 0],
      ["jobs", SIZE.width + SIZE.gapX],
      ["data", 2 * (SIZE.width + SIZE.gapX)],
      ["other", 3 * (SIZE.width + SIZE.gapX)],
    ],
  );
  assert.deepEqual(
    layout.nodes.map((n) => [n.resource.name, n.column, n.y]),
    [
      ["api", "workloads", SIZE.top],
      ["web", "workloads", SIZE.top + SIZE.height + SIZE.gapY],
      ["nightly", "jobs", SIZE.top],
      ["db", "data", SIZE.top],
      ["uploads", "data", SIZE.top + SIZE.height + SIZE.gapY],
      ["thing", "other", SIZE.top],
    ],
  );
  // Two refs to db make one edge; a dependency on a resource not here makes none.
  assert.deepEqual(layout.edges, [
    { from: "res_web", to: "res_db", why: "reads" },
    { from: "res_api", to: "res_uploads", why: "mounts" },
    { from: "res_nightly", to: "res_api", why: "depends on" },
  ]);
  assert.equal(layout.width, 4 * SIZE.width + 3 * SIZE.gapX);
  assert.equal(layout.height, SIZE.top + 2 * SIZE.height + SIZE.gapY);
});

test("an empty environment has no columns", () => {
  assert.deepEqual(layoutCanvas([]), { columns: [], nodes: [], edges: [], width: 0, height: 0 });
});

test("an edge leaves the side that faces its target", () => {
  const a = { resource: r("a", "app"), column: "workloads", x: 0, y: 32 };
  const b = { resource: r("b", "database"), column: "data", x: 592, y: 32 };
  assert.match(edgePath(a, b), /^M 208 70 C /);
  assert.match(edgePath(b, a), /^M 592 70 C .* 208 70$/);
  const c = { resource: r("c", "app"), column: "workloads", x: 0, y: 128 };
  assert.match(edgePath(a, c), /^M 208 70 C 252 70, 252 166, 208 166$/);
});
