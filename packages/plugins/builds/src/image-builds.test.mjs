// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import. The
// image builds' and registries' rules (spec 032 / H11).
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  appendLog,
  buildDurationMs,
  buildEnded,
  buildHref,
  cancellable,
  flavourLabel,
  imageList,
  lastSeq,
  refText,
  registryPrefix,
  repositoryProblem,
  shortCommit,
  strategyLabel,
  testText,
  triggerLabel,
} from "./model.ts";

test("a build has ended once it succeeded, failed, was canceled or skipped", () => {
  for (const status of ["succeeded", "failed", "canceled", "skipped"]) {
    assert.equal(buildEnded({ status }), true, status);
    assert.equal(cancellable({ status }), false, status);
  }
  for (const status of ["queued", "running", "pushing"]) {
    assert.equal(buildEnded({ status }), false, status);
    assert.equal(cancellable({ status }), true, status);
  }
  assert.equal(buildEnded({ status: "constructor" }), false);
  assert.equal(buildEnded({ status: 7 }), false);
});

test("a build's duration runs from its start, to now while it runs", () => {
  const started = "2026-11-23T10:00:00Z";
  const now = Date.parse("2026-11-23T10:01:30Z");
  assert.equal(buildDurationMs({ status: "queued", started_at: null, ended_at: null }, now), null);
  assert.equal(
    buildDurationMs({ status: "running", started_at: started, ended_at: null }, now),
    90_000,
  );
  assert.equal(
    buildDurationMs(
      { status: "succeeded", started_at: started, ended_at: "2026-11-23T10:00:45Z" },
      now,
    ),
    45_000,
  );
  // An ended build with no end time does not keep growing.
  assert.equal(
    buildDurationMs({ status: "failed", started_at: started, ended_at: null }, now),
    null,
  );
  // A clock behind the server never shows a negative duration.
  assert.equal(
    buildDurationMs(
      { status: "running", started_at: started, ended_at: null },
      Date.parse(started) - 5_000,
    ),
    0,
  );
});

test("the source reads as a short commit and the branch or tag it was read at", () => {
  const commit = "0123456789abcdef0123456789abcdef01234567";
  assert.equal(shortCommit({ commit }), "0123456");
  assert.equal(shortCommit({ commit: null }), "—");
  assert.equal(shortCommit(null), "—");
  assert.equal(refText({ ref: "main" }), "main");
  assert.equal(refText({ ref: { branch: "release" } }), "release");
  assert.equal(refText({ ref: { tag: "v1.2.0" } }), "tag v1.2.0");
  assert.equal(refText({ ref: null }), "");
  assert.equal(refText(undefined), "");
});

test("strategies and triggers read as words, unknown ones as themselves", () => {
  assert.equal(strategyLabel("dockerfile"), "Dockerfile");
  assert.equal(strategyLabel("detect"), "Detected");
  assert.equal(strategyLabel("buildpacks"), "Buildpacks");
  assert.equal(strategyLabel("nix"), "nix");
  assert.equal(strategyLabel("constructor"), "constructor");
  assert.equal(strategyLabel(undefined), "—");
  assert.equal(triggerLabel("api"), "Started by hand");
  assert.equal(triggerLabel("deployment"), "A deployment");
  assert.equal(triggerLabel("hook"), "hook");
});

test("images list by process name, and nothing else", () => {
  assert.deepEqual(
    imageList({ worker: "r.test/a/w@sha256:2", web: "r.test/a/web@sha256:1", bad: 3 }),
    [
      ["web", "r.test/a/web@sha256:1"],
      ["worker", "r.test/a/w@sha256:2"],
    ],
  );
  assert.deepEqual(imageList(null), []);
});

test("a build's page is its id, escaped", () => {
  assert.equal(buildHref("bld_1"), "/builds/bld_1");
  assert.equal(buildHref("a/b"), "/builds/a%2Fb");
});

test("following a log adds each line once, in order", () => {
  const l = (seq, line = `line ${seq}`) => ({ seq, part: "head", line });
  let held = [];
  assert.equal(lastSeq(held), 0);
  held = appendLog(held, { lines: [l(1), l(2)] });
  assert.equal(lastSeq(held), 2);
  // A late answer to an earlier read adds nothing twice.
  held = appendLog(held, { lines: [l(2), l(3)] });
  assert.deepEqual(
    held.map((x) => x.seq),
    [1, 2, 3],
  );
  // Nothing new keeps the same list (no re-render).
  const same = appendLog(held, { lines: [] });
  assert.equal(same, held);
  // The marker between the head and the tail is a line like any other.
  held = appendLog(held, { lines: [{ seq: 4, part: "marker", line: "… 10 lines dropped …" }] });
  assert.equal(held.at(-1).part, "marker");
});

test("registries read in words, and their repositories under their prefix", () => {
  assert.equal(flavourLabel("builtin"), "Built in");
  assert.equal(flavourLabel("ghcr"), "GitHub Container Registry");
  assert.equal(flavourLabel("zot"), "zot");
  assert.equal(registryPrefix({ endpoint: "ghcr.io", namespace: "acme" }), "ghcr.io/acme/");
  assert.equal(registryPrefix({ endpoint: "r.test:5000", namespace: null }), "r.test:5000/");
});

test("a connection test says what went wrong, with the registry's own words", () => {
  assert.deepEqual(testText({ registry: "reg_1", ok: true }), {
    ok: true,
    title: "One reached the registry with its credential.",
  });
  assert.deepEqual(
    testText({ registry: "reg_1", ok: false, reason: "credential_refused", detail: "401" }),
    { ok: false, title: "The registry refused the credential.", detail: "401" },
  );
  assert.deepEqual(testText({ registry: "reg_1", ok: false, reason: "constructor" }), {
    ok: false,
    title: "The test failed.",
  });
});

test("a repository name is checked as the server checks it", () => {
  assert.equal(repositoryProblem("team/app"), null);
  assert.equal(repositoryProblem("  web  "), null);
  assert.equal(repositoryProblem(""), "Name a repository.");
  assert.match(repositoryProblem("Team/App") ?? "", /Lower-case/);
  assert.match(repositoryProblem("a//b") ?? "", /Lower-case/);
  assert.equal(repositoryProblem("a".repeat(256)), "At most 255 characters.");
});
