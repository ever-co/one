// Runs with `node --test`: Node strips the types of `node.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  checkView,
  findingView,
  identityView,
  labelChange,
  labelKeyProblem,
  labelsText,
  linkEventView,
  parseLabels,
  uninstallRows,
  uninstallSummary,
} from "./node.ts";

test("the identity line says certificate, token or revoked", () => {
  assert.equal(
    identityView({ certified: true, certificate_until: "2026-12-13T00:00:00Z", revoked_at: null })
      .label,
    "Node certificate",
  );
  assert.match(
    identityView({ certified: true, certificate_until: "2026-12-13T00:00:00Z", revoked_at: null })
      .detail,
    /2026-12-13/,
  );
  assert.equal(
    identityView({ certified: false, certificate_until: null, revoked_at: null }).label,
    "Token only",
  );
  const revoked = identityView({
    certified: true,
    certificate_until: null,
    revoked_at: "2026-11-13T00:00:00Z",
  });
  assert.equal(revoked.label, "Revoked");
  assert.equal(revoked.tone, "danger");
  assert.equal(identityView(null).label, "Not reported");
});

test("findings name the probe and what it measured", () => {
  assert.deepEqual(
    findingView({ probe: "disk", status: "fail", since: "", detail: { free_mib: 700 } }),
    {
      label: "Disk space",
      tone: "danger",
      detail: "0.7 GiB free",
    },
  );
  assert.equal(
    findingView({ probe: "clock", status: "warn", since: "", detail: { offset_ms: 3500 } }).detail,
    "3.5 s off Ever One's clock",
  );
  assert.equal(
    findingView({ probe: "engine", status: "fail", since: "", detail: { answered: false } }).detail,
    "does not answer",
  );
  assert.equal(findingView({ probe: "gpu", status: "warn", since: "" }).label, "gpu");
});

test("link events read as words", () => {
  assert.deepEqual(
    linkEventView({
      event: "up",
      mode: "ws",
      reason: "certificate",
      boot: null,
      agent_version: null,
      at: "",
    }),
    {
      label: "Connected",
      tone: "success",
      detail: "over a WebSocket, with its certificate",
    },
  );
  assert.equal(
    linkEventView({
      event: "down",
      mode: null,
      reason: "bye: shutdown",
      boot: null,
      agent_version: null,
      at: "",
    }).detail,
    "the agent stopped",
  );
  assert.equal(
    linkEventView({
      event: "down",
      mode: null,
      reason: "silent",
      boot: null,
      agent_version: null,
      at: "",
    }).detail,
    "nothing heard for 15 seconds",
  );
  assert.equal(
    linkEventView({
      event: "refused",
      mode: null,
      reason: "revoked: this node was revoked",
      boot: null,
      agent_version: null,
      at: "",
    }).detail,
    "the node is revoked",
  );
  assert.equal(
    linkEventView({
      event: "refused",
      mode: null,
      reason: "odd: thing",
      boot: null,
      agent_version: null,
      at: "",
    }).detail,
    "odd: thing",
  );
});

test("labels parse like Kubernetes node labels and ever. is Ever One's", () => {
  assert.deepEqual(parseLabels("tier=prod\nzone = a, team=web"), {
    labels: { tier: "prod", zone: "a", team: "web" },
  });
  assert.deepEqual(parseLabels("example.com/team=web"), { labels: { "example.com/team": "web" } });
  assert.deepEqual(parseLabels("flag="), { labels: { flag: "" } });
  for (const bad of [
    "tier",
    "=prod",
    "ever.region=x",
    "tier=pr od",
    "-x=1",
    "a/b/c=1",
    "Example.com/x=1",
  ]) {
    assert.ok("error" in parseLabels(bad), bad);
  }
  assert.equal(labelKeyProblem("tier"), null);
  assert.match(labelKeyProblem("ever.arch"), /Ever One/);
});

test("a label change sets, removes and leaves", () => {
  assert.deepEqual(labelChange({ tier: "prod", zone: "a" }, { tier: "test", team: "web" }), {
    tier: "test",
    team: "web",
    zone: null,
  });
  assert.deepEqual(labelChange({ tier: "prod" }, { tier: "prod" }), {});
  assert.equal(labelsText({ zone: "a", tier: "prod" }), "tier=prod\nzone=a");
  assert.equal(labelsText(undefined), "");
});

test("the uninstall plan reads as plan rows, the stop last", () => {
  const plan = [
    { act: "leave", kind: "container", name: "web", why: "a workload; it keeps running" },
    {
      act: "remove",
      kind: "file",
      name: "/usr/local/bin/ever-node",
      why: "installed with the agent",
    },
    { act: "stop", kind: "unit", name: "ever-one-agent.service", why: "the agent stops" },
    { act: "stop", kind: "unit", name: "", why: "stop it yourself" },
  ];
  const rows = uninstallRows(plan);
  assert.equal(rows.length, 3);
  assert.deepEqual(rows[0], {
    action: "unchanged",
    target: "web",
    kind: "container",
    changes: ["a workload; it keeps running"],
  });
  assert.equal(rows[2].kind, "unit (stops last)");
  assert.deepEqual(uninstallSummary(plan), { removed: 1, left: 1 });
});

test("validation checks carry their tone", () => {
  assert.deepEqual(
    checkView({ check: "kernel", status: "fail", detail: "4.19 is older than 5.10" }),
    {
      tone: "danger",
      label: "kernel: 4.19 is older than 5.10",
    },
  );
  assert.equal(checkView({ check: "ports", status: "warn", detail: "80 in use" }).tone, "warning");
  assert.equal(checkView({ check: "cpus", status: "pass", detail: "" }).label, "cpus");
});
