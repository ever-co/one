// Runs with `node --test` (no test framework): Node strips the types of `targets.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  capabilityLines,
  formOf,
  healthView,
  hourly,
  isolationLabel,
  kindLabel,
  labelList,
  policyBody,
  policyLines,
  where,
} from "./targets.ts";

const full = {
  arch: ["x86_64", "arm64"],
  protocols: { tcp: true, udp: true, http: true },
  public_ingress: true,
  volumes: "network",
  max_replicas: 100,
  exec: true,
  logs: true,
  metrics: true,
  regions: ["eu-central"],
};

test("kinds and health read in words, and an unknown one reads as itself", () => {
  assert.equal(kindLabel("node"), "Server");
  assert.equal(kindLabel("kubernetes"), "Kubernetes cluster");
  assert.equal(kindLabel("something-new"), "something-new");
  assert.equal(kindLabel("constructor"), "constructor");
  assert.deepEqual(healthView("healthy"), { label: "Healthy", tone: "success" });
  assert.deepEqual(healthView("unreachable"), { label: "Unreachable", tone: "danger" });
  // A health a newer release reports is not shown as healthy.
  assert.deepEqual(healthView("draining"), { label: "No report yet", tone: "neutral" });
  assert.equal(isolationLabel("vm"), "Its own virtual machine");
  assert.equal(isolationLabel("other"), "other");
});

test("where a target is: regions, then architectures", () => {
  assert.equal(where({ capabilities: full }), "eu-central · x86_64 · arm64");
  assert.equal(where({ capabilities: {} }), "-");
});

test("capabilities say what a target can and cannot do", () => {
  const lines = Object.fromEntries(capabilityLines(full).map((l) => [l.label, l.value]));
  assert.equal(lines.Architectures, "x86_64, arm64");
  assert.equal(lines.Protocols, "TCP, UDP, HTTP");
  assert.equal(lines["Public ingress"], "Yes");
  assert.equal(lines.Volumes, "Network");
  assert.equal(lines["Replicas per process"], "Up to 100");
  assert.equal(lines.GPU, "No");
  // A key that was not sent is absent, never true.
  const bare = Object.fromEntries(capabilityLines({}).map((l) => [l.label, l.value]));
  assert.equal(bare.Architectures, "Not reported");
  assert.equal(bare.Protocols, "None");
  assert.equal(bare["Public ingress"], "No");
  assert.equal(bare.Volumes, "None");
  assert.equal(bare["Replicas per process"], "No stated limit");
  assert.equal(bare.Kubernetes, undefined);
  const cluster = capabilityLines({ kubernetes_version: "1.33" });
  assert.deepEqual(cluster.at(-1), { label: "Kubernetes", value: "1.33" });
});

test("labels: the person's first, the platform's last", () => {
  assert.deepEqual(labelList({ "ever.server": "srv_1", team: "web", tier: "" }), [
    "team=web",
    "tier",
    "ever.server=srv_1",
  ]);
});

test("money per hour", () => {
  assert.equal(hourly(1_500_000), "$1.50");
  assert.equal(hourly(0), "$0.00");
  assert.equal(hourly(1_500), "$0.0015");
  assert.equal(hourly(250_000), "$0.25");
});

test("a policy in words; one without rules says nothing", () => {
  assert.deepEqual(policyLines(null), []);
  const none = {
    version: 3,
    allowed_target_kinds: null,
    allowed_regions: null,
    min_isolation: null,
    max_hourly_cost_micro_usd: null,
  };
  assert.deepEqual(policyLines(none), []);
  assert.deepEqual(
    policyLines({
      version: 4,
      allowed_target_kinds: ["kubernetes", "node"],
      allowed_regions: ["eu-central"],
      min_isolation: "hardened",
      max_hourly_cost_micro_usd: 2_000_000,
    }),
    [
      "Only these kinds: Kubernetes cluster, Server",
      "Only these regions: eu-central",
      "Shared targets need at least: Hardened",
      "At most $2.00 per hour",
    ],
  );
});

test("the policy form round-trips and leaves out what is not set", () => {
  const policy = {
    version: 4,
    allowed_target_kinds: ["kubernetes"],
    allowed_regions: ["eu-central", "eu-west"],
    min_isolation: "hardened",
    max_hourly_cost_micro_usd: 1_500_000,
  };
  const form = formOf(policy);
  assert.deepEqual(form, {
    kinds: ["kubernetes"],
    regions: "eu-central, eu-west",
    minIsolation: "hardened",
    maxHourly: "1.5",
  });
  assert.deepEqual(policyBody(form), {
    body: {
      allowed_target_kinds: ["kubernetes"],
      allowed_regions: ["eu-central", "eu-west"],
      min_isolation: "hardened",
      max_hourly_cost_micro_usd: 1_500_000,
    },
  });
  // An empty form is an empty version: everything allowed again.
  assert.deepEqual(policyBody(formOf(null)), { body: {} });
  assert.ok("error" in policyBody({ ...formOf(null), maxHourly: "cheap" }));
  assert.ok("error" in policyBody({ ...formOf(null), maxHourly: "-1" }));
  assert.ok("error" in policyBody({ ...formOf(null), regions: "r".repeat(64) }));
  assert.deepEqual(policyBody({ ...formOf(null), maxHourly: "0" }), {
    body: { max_hourly_cost_micro_usd: 0 },
  });
});
