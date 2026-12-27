// Runs with `node --test` (no test framework): Node strips the types of `palette.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { matchHosting, pastedResource } from "./palette.ts";

const R = [
  { id: "res_1", name: "web", kind: "app", environment: "production" },
  { id: "res_2", name: "web", kind: "app", environment: "staging" },
  { id: "res_3", name: "worker", kind: "app", environment: "production" },
  { id: "res_4", name: "db", kind: "database", environment: "production" },
  { id: "res_5", name: "webhooks-relay", kind: "job", environment: "production" },
];
const ENVS = ["production", "staging", "preview"];

test("a pasted resource id opens its permalink", () => {
  assert.deepEqual(pastedResource(" res_01JC0000000000 "), {
    label: "Open res_01JC0000000000",
    hint: "Resource id",
    href: "/r/res_01JC0000000000",
  });
  assert.equal(pastedResource("res_x"), null);
  assert.equal(pastedResource("web"), null);
});

test("a name matches best when exact, then by its start, then anywhere", () => {
  assert.deepEqual(
    matchHosting("shop", R, ENVS, "web").map((i) => i.label),
    ["production/web", "staging/web", "production/webhooks-relay"],
  );
  assert.equal(matchHosting("shop", R, ENVS, "web")[0].href, "/projects/shop/env/production/r/web");
});

test("environment/name narrows to one environment", () => {
  assert.deepEqual(
    matchHosting("shop", R, ENVS, "staging/web").map((i) => i.label),
    ["staging/web"],
  );
  assert.deepEqual(
    matchHosting("shop", R, ENVS, "prod/w").map((i) => i.label),
    ["production/web", "production/webhooks-relay", "production/worker"],
  );
  assert.deepEqual(matchHosting("shop", R, ENVS, "nowhere/web"), []);
});

test("an environment and a kind match too", () => {
  const staging = matchHosting("shop", R, ENVS, "stag");
  assert.deepEqual(staging[0], {
    label: "staging",
    hint: "Environment",
    href: "/projects/shop/resources?env=staging",
  });
  assert.deepEqual(
    matchHosting("shop", R, ENVS, "database").map((i) => i.label),
    ["production/db"],
  );
  assert.deepEqual(matchHosting("shop", R, ENVS, "  "), []);
  assert.equal(matchHosting("shop", R, ENVS, "w", 2).length, 2);
});
