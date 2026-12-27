// Runs with `node --test` (no test framework): Node strips the types of `v2.ts` on import.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { clean, EMPTY, palette, reduce, refused, seed, validProfile } from "./v2.ts";

const commands = JSON.parse(readFileSync(new URL("./commands.json", import.meta.url), "utf8"));

test("control messages add up to the panel's state", () => {
  let s = EMPTY;
  s = reduce(s, { kind: "profile", payload: { sessionId: "s", profileName: "staging" } });
  s = reduce(s, {
    kind: "plan",
    payload: {
      sessionId: "s",
      projectRef: "p",
      dataDiffSummary: "2 facts",
      previewRenderUrl: "https://one-preview.ever.app/p",
      applied: false,
    },
  });
  const cp = (id) => ({
    kind: "checkpoint",
    payload: {
      checkpointId: id,
      sessionId: "s",
      dataRepoRef: `refs/ever/${id}`,
      conversationRef: id,
    },
  });
  s = reduce(reduce(reduce(s, cp("c1")), cp("c2")), cp("c1"));
  s = reduce(s, {
    kind: "worker",
    payload: { workerId: "w1", sessionId: "s", agentName: "seo", status: "running" },
  });
  s = reduce(s, {
    kind: "worker",
    payload: { workerId: "w1", sessionId: "s", agentName: "seo", status: "done" },
  });
  assert.equal(s.profile, "staging");
  assert.equal(s.plan.previewRenderUrl, "https://one-preview.ever.app/p");
  assert.deepEqual(
    s.checkpoints.map((c) => c.checkpointId),
    ["c2", "c1"],
    "one entry per checkpoint, newest last",
  );
  assert.deepEqual(s.workers, [
    { workerId: "w1", sessionId: "s", agentName: "seo", status: "done" },
  ]);
  assert.equal(reduce(s, { kind: "mystery" }), s, "an unknown kind changes nothing");
  assert.equal(reduce(s, null), s);
});

test("notices and hooks keep the newest few", () => {
  let s = EMPTY;
  for (let i = 0; i < 9; i++) {
    s = reduce(s, { kind: "notice", payload: { sessionId: "s", op: "plan", text: `n${i}` } });
  }
  assert.deepEqual(
    s.notices.map((n) => n.text),
    ["n4", "n5", "n6", "n7", "n8"],
  );
});

test("the palette is the framework's set, grouped, plus the session's MCP prompts", () => {
  const groups = palette(commands.groups, [
    {
      server: "github",
      prompt: "triage",
      slash: "/mcp__github__triage",
      source: "connected-mcp-server",
    },
  ]);
  assert.deepEqual(
    groups.map((g) => g.label),
    ["Teach", "Direct", "Inspect", "Operate", "MCP prompts"],
  );
  assert.ok(groups.find((g) => g.key === "operate").commands.some((c) => c.slash === "/rewind"));
  const found = palette(commands.groups, [], "/REW");
  assert.deepEqual(
    found.flatMap((g) => g.commands.map((c) => c.slash)),
    ["/rewind"],
  );
  assert.deepEqual(palette(commands.groups, [], "nothing-like-this"), []);
});

test("profile names and clean reports", () => {
  assert.equal(validProfile("staging"), true);
  assert.equal(validProfile("Staging!"), false);
  assert.equal(validProfile(""), false);
  assert.equal(validProfile("-x"), false, "a name starts with a letter or digit");
  assert.equal(
    clean({ schemaErrors: [], staleFacts: [], contradictions: [], mutated: false }),
    true,
  );
  assert.equal(
    clean({
      schemaErrors: ["ever.yml is missing"],
      staleFacts: [],
      contradictions: [],
      mutated: false,
    }),
    false,
  );
});

test("saved state fills in what the connection has not reported", () => {
  const live = reduce(EMPTY, {
    kind: "checkpoint",
    payload: { checkpointId: "c2", sessionId: "s", dataRepoRef: "r2", conversationRef: "c2" },
  });
  const s = seed(live, {
    sessionId: "s",
    activeProfileName: "staging",
    checkpointRefs: [
      { checkpointId: "c1", dataRepoRef: "r1", conversationRef: "c1" },
      { checkpointId: "c2", dataRepoRef: "old", conversationRef: "c2" },
    ],
    backgroundWorkerIds: ["w1"],
  });
  assert.equal(s.profile, "staging");
  assert.deepEqual(
    s.checkpoints.map((c) => [c.checkpointId, c.dataRepoRef]),
    [
      ["c1", "r1"],
      ["c2", "r2"],
    ],
    "the live report wins",
  );
  assert.deepEqual(
    s.workers.map((w) => [w.workerId, w.status]),
    [["w1", "unknown"]],
  );
  assert.equal(
    seed({ ...EMPTY, profile: "live" }, { ...emptySaved(), activeProfileName: "x" }).profile,
    "live",
  );
});

function emptySaved() {
  return { sessionId: "s", activeProfileName: null, checkpointRefs: [], backgroundWorkerIds: [] };
}

test("a worker's update keeps its place; a refusal reaches the notice line", () => {
  const w = (id, status) => ({
    kind: "worker",
    payload: { workerId: id, sessionId: "s", agentName: id, status },
  });
  let s = reduce(reduce(EMPTY, w("a", "running")), w("b", "running"));
  s = reduce(s, w("a", "done"));
  assert.deepEqual(
    s.workers.map((x) => [x.workerId, x.status]),
    [
      ["a", "done"],
      ["b", "running"],
    ],
  );
  const r = refused(EMPTY, "s", "Not done: the session has ended.");
  assert.equal(r.notices.at(-1).text, "Not done: the session has ended.");
});
