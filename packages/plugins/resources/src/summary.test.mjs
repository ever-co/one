// Runs with `node --test` (no test framework): Node strips the types of `summary.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { byEnvironment, compareEnvironments, countByGroup } from "./summary.ts";

const r = (environment, name, phase, spec = {}, kind = "app") => ({
  environment,
  name,
  kind,
  spec,
  status: { phase },
});

test("resources count by what their phase means", () => {
  const counts = countByGroup([
    r("production", "web", "running"),
    r("production", "api", "running"),
    r("production", "db", "failed"),
    r("preview", "web", "pending-target"),
    r("preview", "job", "asleep"),
    r("preview", "x", "something-new"),
  ]);
  assert.deepEqual(counts, { running: 2, working: 1, attention: 1, waiting: 1, resting: 1 });
  assert.deepEqual(countByGroup([]), {
    running: 0,
    working: 0,
    attention: 0,
    waiting: 0,
    resting: 0,
  });
});

test("resources group by environment", () => {
  const groups = byEnvironment([r("production", "web", "running"), r("preview", "web", "running")]);
  assert.deepEqual([...groups.keys()], ["production", "preview"]);
  assert.equal(groups.get("production")?.length, 1);
});

test("two environments compare by kind and name", () => {
  const production = [
    r("production", "web", "running", {
      image: "a/web:1",
      processes: [{ name: "web", replicas: 3 }],
    }),
    r("production", "worker", "running", { image: "a/worker:1" }),
    r("production", "db", "running", { engine: "postgres", version: "17" }, "database"),
  ];
  const preview = [
    r("preview", "web", "running", { image: "a/web:2" }),
    r("preview", "db", "running", { engine: "postgres", version: "16" }, "database"),
    r("preview", "cache", "running", { image: "a/cache:1" }),
  ];
  assert.deepEqual(
    compareEnvironments(production, preview),
    [
      { name: "cache", kind: "app", state: "right", changes: [] },
      {
        name: "web",
        kind: "app",
        state: "differs",
        changes: ["image a/web:1 → a/web:2", "replicas 3 → 1"],
      },
      { name: "worker", kind: "app", state: "left", changes: [] },
      { name: "db", kind: "database", state: "differs", changes: ["other settings"] },
    ].sort((a, b) => `${a.kind}/${a.name}`.localeCompare(`${b.kind}/${b.name}`)),
  );
  // Known-good control: an environment compared with itself has no difference.
  assert.ok(compareEnvironments(production, production).every((d) => d.state === "same"));
});
