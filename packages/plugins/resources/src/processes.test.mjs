// Runs with `node --test` (no test framework): Node strips the types of `processes.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { healthText, lastExitText, limitsText, replicasText, stateView } from "./processes.ts";

test("a state reads as a chip, and one the console does not know is unknown", () => {
  assert.deepEqual(stateView("degraded"), { label: "Crash looping", tone: "danger" });
  assert.deepEqual(stateView("absent"), { label: "Not running", tone: "warning" });
  assert.deepEqual(stateView("hibernating"), { label: "Unknown", tone: "neutral" });
});

test("replicas say the ready ones and the ones still being replaced", () => {
  assert.equal(
    replicasText({ replicas: { desired: 2, ready: 2 }, replacing: null }),
    "2 / 2 ready",
  );
  assert.equal(
    replicasText({ replicas: { desired: 2, ready: 1 }, replacing: { ready: 1 } }),
    "1 / 2 ready (1 of the previous definition)",
  );
});

test("the last exit, limits and health read as people say them", () => {
  assert.equal(lastExitText({ code: 137, reason: "oom-killed" }), "exit 137 (oom-killed)");
  assert.equal(lastExitText({ code: 1 }), "exit 1");
  assert.equal(lastExitText(null), null);
  assert.equal(limitsText({ cpu_millis: 500, memory_mib: 256 }), "0.5 CPU · 256 MiB");
  assert.equal(limitsText({ cpu_millis: 0, memory_mib: 0 }), "CPU: default · memory: default");
  assert.equal(limitsText(null), "—");
  assert.equal(
    healthText({
      conditions: [{ kind: "ready", status: false, reason: "probe failed" }],
      replicas: { desired: 1, ready: 0 },
      state: "not-ready",
    }),
    "ready: probe failed",
  );
  assert.equal(
    healthText({ conditions: [], replicas: { desired: 1, ready: 1 }, state: "running" }),
    "Healthy",
  );
});
