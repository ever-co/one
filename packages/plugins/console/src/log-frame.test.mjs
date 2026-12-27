// Runs with `node --test` (no test framework): Node strips the types of `log-frame.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { decodeLogFrame, endedBecause, entryLine } from "./log-frame.ts";

const entry = {
  requestId: "r1",
  route: "/jobs",
  tier: "cached",
  cacheHit: true,
  provenance: {},
  timestamp: "2026-10-21T10:00:00Z",
  level: "info",
  source: "runtime",
  message: "warm",
};

test("decodes both carriers", () => {
  // The entry inline.
  assert.deepEqual(decodeLogFrame({ kind: "log", entry }), { kind: "entry", entry });
  // The entry as plain JSON in `data`.
  assert.deepEqual(decodeLogFrame({ kind: "log", data: JSON.stringify(entry) }), {
    kind: "entry",
    entry,
  });
  // A job event JSON-encoded in `data`.
  assert.deepEqual(
    decodeLogFrame({
      kind: "log",
      data: JSON.stringify({ name: "push-back", data: { ok: true, result: "pushed" } }),
    }),
    { kind: "event", name: "push-back", data: { ok: true, result: "pushed" } },
  );
  assert.deepEqual(decodeLogFrame({ kind: "log", data: JSON.stringify({ name: "ended" }) }), {
    kind: "event",
    name: "ended",
    data: {},
  });
});

test("reads a log line as the framework's codec writes it", () => {
  // Exactly Zero's `encodeLogFrame` (packages/plugins/logs/src/relay/log-frame.ts).
  const encodeLogFrame = (e) => ({
    kind: "log",
    data: Buffer.from(JSON.stringify(e), "utf8").toString("base64"),
  });
  const unicode = { ...entry, message: "café ✓ 日本" };
  assert.deepEqual(decodeLogFrame(encodeLogFrame(entry)), { kind: "entry", entry });
  assert.deepEqual(decodeLogFrame(encodeLogFrame(unicode)), { kind: "entry", entry: unicode });
  // The base64 carrier is for log lines only, and garbage is still dropped.
  for (const frame of [
    encodeLogFrame({ name: "push-back", data: { ok: true } }),
    encodeLogFrame({ level: "info" }),
    { kind: "log", data: Buffer.from([0xff, 0xfe, 0x7b]).toString("base64") },
    { kind: "log", data: "%%%" },
  ]) {
    assert.equal(decodeLogFrame(frame), null, JSON.stringify(frame));
  }
});

test("drops a frame with neither carrier", () => {
  for (const frame of [
    { kind: "log" },
    { kind: "log", data: "not json" },
    { kind: "log", data: JSON.stringify({ level: "info" }) },
    { kind: "log", data: JSON.stringify([1, 2]) },
    { kind: "log", data: { ok: true } },
    { kind: "log", entry: { level: "info" } },
    { kind: "log", entry: "" },
  ]) {
    assert.equal(decodeLogFrame(frame), null, JSON.stringify(frame));
  }
});

test("reads legacy runner notes", () => {
  assert.deepEqual(
    decodeLogFrame({ kind: "log", entry: "save", data: { ok: false, result: "no-checkout" } }),
    { kind: "event", name: "save", data: { ok: false, result: "no-checkout" } },
  );
  assert.deepEqual(decodeLogFrame({ kind: "log", entry: "push-back" }), {
    kind: "event",
    name: "push-back",
    data: {},
  });
});

test("a log line is one safe terminal line", () => {
  assert.equal(entryLine(entry), "[info] runtime: warm");
  assert.equal(
    entryLine({ ...entry, message: "a\r\n\u001b[2Jb" }),
    "[info] runtime: a   [2Jb",
    "no escape reaches the terminal",
  );
  assert.equal(endedBecause("idle"), "nobody had watched it for a while");
  assert.equal(endedBecause("something-new"), "the platform ended it");
});
