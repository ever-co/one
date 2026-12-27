// Runs with `node --test` (no test framework): Node strips the types of `rollout.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  partitionTargets,
  placedOn,
  placementBody,
  planHeadline,
  rolloutNote,
  rolloutPlanLines,
  startedNote,
  targetText,
} from "./rollout.ts";

const target = (over) => ({
  id: "tgt_1",
  scope: "workspace",
  kind: "node",
  name: "eu-1",
  health: "healthy",
  capabilities: { regions: ["eu-central"], arch: ["x86_64"] },
  ...over,
});

test("a picker entry names the target, what it is, and a problem", () => {
  assert.equal(targetText(target({})), "eu-1 (Server, eu-central)");
  assert.equal(
    targetText(target({ kind: "kubernetes", capabilities: {} })),
    "eu-1 (Kubernetes cluster)",
  );
  assert.equal(targetText(target({ kind: "new-kind" })), "eu-1 (new-kind, eu-central)");
  assert.equal(
    targetText(target({ health: "unreachable" })),
    "eu-1 (Server, eu-central) · unreachable",
  );
  assert.equal(targetText(target({ health: "degraded" })), "eu-1 (Server, eu-central) · degraded");
});

test("the picker lists the team's own targets, then the offered ones, by name", () => {
  const groups = partitionTargets([
    target({ id: "tgt_3", name: "zeta" }),
    target({ id: "tgt_2", name: "shared", scope: "platform" }),
    target({ id: "tgt_1", name: "alpha" }),
  ]);
  assert.deepEqual(
    groups.own.map((t) => t.name),
    ["alpha", "zeta"],
  );
  assert.deepEqual(
    groups.offered.map((t) => t.name),
    ["shared"],
  );
});

test("a placement reads as its target's name, or its id when the team cannot see it", () => {
  assert.equal(placedOn(null, [target({})]), null);
  assert.equal(placedOn({ target: "tgt_1" }, [target({})]), "eu-1");
  assert.equal(placedOn({ target: "tgt_gone" }, [target({})]), "tgt_gone");
});

test("the move body: a target, an architecture when one is asked, or no placement", () => {
  assert.deepEqual(placementBody("tgt_1", ""), { placement: { target: "tgt_1" } });
  assert.deepEqual(placementBody("tgt_1", "arm64"), {
    placement: { target: "tgt_1", constraints: { arch: "arm64" } },
  });
  assert.deepEqual(placementBody("", "arm64"), { placement: null });
});

const plan = (over) => ({
  resource: "res_1",
  target: { id: "tgt_1", name: "eu-1", kind: "node" },
  release: null,
  current_release: null,
  summary: "",
  noop: false,
  disruptive: false,
  plan: { processes: [] },
  ...over,
});

test("a plan as lines: processes, routes, volumes, each with its reasons", () => {
  assert.deepEqual(
    rolloutPlanLines({
      processes: [
        { name: "web", action: "replace", reasons: ["image changed", "env changed"] },
        { name: "worker", action: "noop" },
        { name: "old", action: "delete", reasons: [] },
      ],
      routes: [{ name: "web", action: "create", reasons: ["new route"] }],
      volumes: [{ name: "data", action: "update-in-place" }],
    }),
    [
      "± process web (replace): image changed; env changed",
      "= process worker (unchanged)",
      "- process old (delete)",
      "+ route web (create): new route",
      "~ volume data (update in place)",
    ],
  );
  // An action a newer release adds is shown as it is, never as "unchanged".
  assert.deepEqual(rolloutPlanLines({ processes: [{ name: "web", action: "pause" }] }), [
    "? process web (pause)",
  ]);
  assert.deepEqual(rolloutPlanLines({ processes: [] }), []);
});

test("the plan's headline warns before something that runs is restarted", () => {
  assert.deepEqual(planHeadline(plan({ noop: true })), {
    text: "eu-1 already runs exactly this.",
    tone: "success",
  });
  assert.equal(planHeadline(plan({ disruptive: true })).tone, "warning");
  assert.equal(planHeadline(plan({})).tone, "info");
});

test("a started rollout says whether it runs now or waits its turn", () => {
  const started = { deployment: { id: "dpl_1", status: "queued", target: "tgt_1" }, program: "p" };
  assert.match(startedNote({ ...started, queued: false }), /being applied/);
  assert.match(startedNote({ ...started, queued: true }), /starts when it ends/);
});

test("the last rollout is mentioned only when it did not go live", () => {
  assert.equal(rolloutNote(undefined), null);
  assert.equal(rolloutNote([{ type: "Rollout", status: "true", reason: "Complete" }]), null);
  assert.equal(rolloutNote([{ type: "Rollout", status: "unknown", reason: "Progressing" }]), null);
  assert.deepEqual(rolloutNote([{ type: "Rollout", status: "false", reason: "Canceled" }]), {
    text: "The last rollout was canceled.",
    tone: "neutral",
  });
  assert.deepEqual(
    rolloutNote([
      { type: "Placed", status: "true" },
      { type: "Rollout", status: "false", reason: "Failed", message: "not ready after 600 s" },
    ]),
    { text: "The last rollout failed: not ready after 600 s", tone: "danger" },
  );
});
