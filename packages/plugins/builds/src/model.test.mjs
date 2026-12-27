// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildLogsHref,
  durationMs,
  exitText,
  formatDuration,
  purposeLabel,
  unfinished,
} from "./model.ts";

test("purposes read as people say them", () => {
  assert.equal(purposeLabel("render"), "Build");
  assert.equal(purposeLabel("plugins"), "Plugins");
  assert.equal(purposeLabel("site_publish"), "Site publish");
  assert.equal(purposeLabel(""), "Task");
  assert.equal(purposeLabel("constructor"), "Constructor");
});

test("durations run to the end, or to now while unfinished", () => {
  const created_at = "2026-10-20T10:00:00Z";
  const start = Date.parse(created_at);
  assert.equal(
    durationMs({ state: "done", created_at, ended_at: "2026-10-20T10:01:05Z" }, 0),
    65_000,
  );
  assert.equal(durationMs({ state: "running", created_at, ended_at: null }, start + 3000), 3000);
  assert.equal(durationMs({ state: "failed", created_at, ended_at: null }, start + 3000), null);
  assert.equal(durationMs({ state: "done", created_at: "nope", ended_at: null }, 0), null);
  assert.equal(unfinished({ state: "starting", ended_at: null }), true);
  assert.equal(unfinished({ state: "done", ended_at: null }), false);
});

test("durations and exit codes format compactly", () => {
  assert.equal(formatDuration(null), "—");
  assert.equal(formatDuration(450), "0s");
  assert.equal(formatDuration(45_000), "45s");
  assert.equal(formatDuration(185_000), "3m 05s");
  assert.equal(formatDuration(2 * 3_600_000 + 7 * 60_000), "2h 07m");
  assert.equal(exitText(0), "0");
  assert.equal(exitText(null), "—");
});

test("build logs are the project's logs, filtered", () => {
  assert.equal(buildLogsHref("my app"), "/projects/my%20app/logs?source=build");
});
