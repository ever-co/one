// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  deliveryView,
  endpointUrlError,
  eventsSummary,
  groupEventTypes,
  health,
  responseText,
  retryable,
} from "./model.ts";

test("endpoints are https, or http on this machine", () => {
  for (const ok of [
    "https://hooks.example.com/x",
    " https://hooks.example.com:8443/a?b=c ",
    "http://localhost:3000/hook",
    "http://127.0.0.1/hook",
    "http://[::1]:8080/hook",
  ]) {
    assert.equal(endpointUrlError(ok), null, ok);
  }
  assert.match(endpointUrlError("http://hooks.example.com/x"), /https/);
  assert.match(endpointUrlError("http://localhost.evil.example/x"), /https/);
  assert.match(endpointUrlError("ftp://hooks.example.com"), /https/);
  assert.match(endpointUrlError("hooks.example.com"), /not a URL/);
  assert.match(endpointUrlError("https://user:pass@hooks.example.com"), /Credentials/);
  assert.match(endpointUrlError(""), /Enter/);
  assert.match(endpointUrlError(`https://x.example/${"a".repeat(2100)}`), /too long/);
});

test("health: disabled beats failing beats active", () => {
  assert.deepEqual(health({ enabled: true, failing_since: null, disabled_reason: null }), {
    label: "Active",
    tone: "success",
  });
  assert.equal(health({ enabled: true, failing_since: "2026-10-01T00:00:00Z" }).label, "Failing");
  assert.equal(
    health({ enabled: false, failing_since: "2026-10-01T00:00:00Z", disabled_reason: "x" }).label,
    "Disabled",
  );
});

test("deliveries", () => {
  assert.equal(deliveryView("succeeded").label, "Delivered");
  assert.equal(deliveryView("failed").tone, "danger");
  assert.equal(deliveryView("weird").label, "weird");
  assert.equal(retryable({ status: "pending" }), false);
  assert.equal(retryable({ status: "failed" }), true);
  assert.equal(responseText({ response_status: 500, attempts: 3 }), "HTTP 500");
  assert.equal(responseText({ response_status: null, attempts: 2 }), "No response");
  assert.equal(responseText({ response_status: null, attempts: 0 }), "Not sent yet");
});

test("event selections read plainly", () => {
  assert.equal(eventsSummary([]), "All events");
  assert.equal(eventsSummary(["a.b"]), "a.b");
  assert.equal(eventsSummary(["a.b", "c.d", "e.f", "g.h"]), "a.b, c.d and 2 more");
  const groups = groupEventTypes([
    { type: "project.created" },
    { type: "deployment.created" },
    { type: "project.deleted" },
  ]);
  assert.deepEqual(
    groups.map(([g, ts]) => [g, ts.length]),
    [
      ["project", 2],
      ["deployment", 1],
    ],
  );
});
