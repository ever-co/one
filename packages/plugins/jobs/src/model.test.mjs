// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  commandLine,
  commandText,
  inZone,
  jobState,
  joinPages,
  mayRunIn,
  mayRunJob,
  maySuspend,
  reasonWords,
  runBody,
  runCli,
  runDuration,
  runNowRequest,
  splitCommand,
  stoppable,
  suspendRequest,
  validTaskName,
} from "./model.ts";

const holds =
  (...permissions) =>
  (permission) =>
    permissions.includes(permission);
const form = (over) => ({ line: "true", process: "", timeout: "", inReplica: false, ...over });

test("a command line splits into arguments as a shell splits words", () => {
  assert.deepEqual(splitCommand("  bin/rails   db:migrate "), ["bin/rails", "db:migrate"]);
  assert.deepEqual(splitCommand(`echo "a b" 'c "d"' e\\ f`), ["echo", "a b", 'c "d"', "e f"]);
  assert.deepEqual(splitCommand(`echo "say \\"hi\\" \\n"`), ["echo", 'say "hi" \\n']);
  assert.deepEqual(splitCommand(`x ""`), ["x", ""], "an empty argument is one");
  assert.deepEqual(splitCommand("echo $HOME; ls | wc"), ["echo", "$HOME;", "ls", "|", "wc"]);
  assert.deepEqual(splitCommand(""), []);
  assert.equal(splitCommand(`echo "one`), null);
  assert.equal(splitCommand("echo 'one"), null);
});

test("what is shown of a command splits back into the same arguments", () => {
  for (const command of [
    ["bin/report", "--day=2026-12-01"],
    ["echo", "a b", "it's", "", 'say "hi"', "$HOME", "back\\slash"],
  ]) {
    assert.deepEqual(splitCommand(commandLine(command)), command);
  }
  assert.equal(commandText(["sh", "-c", "ls | wc -l"]), "ls | wc -l");
  assert.equal(commandText(["sh", "-c", "ls", "x"]), "sh -c ls x");
});

test("the form becomes the body the server takes, or names the field that is wrong", () => {
  assert.deepEqual(runBody(form({ line: "bin/check" })), {
    ok: true,
    body: { command: ["bin/check"] },
  });
  assert.deepEqual(
    runBody(form({ line: "x", process: " worker ", timeout: "86400", inReplica: true })),
    { ok: true, body: { command: ["x"], process: "worker", timeout_s: 86400, mode: "exec" } },
  );
  for (const line of ["", "   ", '""', '"open']) {
    assert.equal(runBody(form({ line })).field, "line", `line: ${line}`);
  }
  for (const timeout of ["0", "86401", "1.5", "1e3", "-4", "ten"]) {
    assert.equal(runBody(form({ timeout })).field, "timeout", `timeout: ${timeout}`);
  }
});

test("the command for a terminal is the same run, and there is none for a run in a replica", () => {
  assert.equal(
    runCli("res_1", { command: ["echo", "a b"], process: "web", timeout_s: 60 }),
    "ever-one run res_1 --process web --timeout 60 -- echo 'a b'",
  );
  assert.equal(runCli("res_1", { command: ["ls"], mode: "exec" }), null);
});

test("running needs the right the environment asks for", () => {
  assert.equal(mayRunIn(holds("jobs:run"), "open"), true);
  assert.equal(mayRunIn(holds("jobs:run"), "protected"), false);
  assert.equal(mayRunIn(holds("jobs:run"), "unknown"), false, "not known is taken as protected");
  assert.equal(mayRunIn(holds("jobs:run", "jobs:run-protected"), "protected"), true);
  assert.equal(mayRunIn(holds("jobs:run-protected"), "open"), false);
});

test("a server's tasks need their own rights, whatever an environment says", () => {
  const builtIn = { scope: "server-task", schedule: "@daily" };
  const host = { scope: "host-task", schedule: "@daily" };
  const run = holds("jobs:run");
  const all = holds("jobs:run", "jobs:write", "jobs:host-tasks");
  assert.equal(mayRunJob(run, builtIn, "unknown"), true);
  assert.equal(mayRunJob(run, host, "open"), false);
  assert.equal(mayRunJob(holds("jobs:host-tasks"), host, "open"), false);
  assert.equal(mayRunJob(all, host, "unknown"), true);
  assert.equal(mayRunJob(all, host, "unknown", false), false, "host tasks are off");
  assert.equal(mayRunJob(all, builtIn, "unknown", false), true);
  assert.equal(maySuspend(holds("jobs:write"), builtIn), true);
  assert.equal(maySuspend(holds("jobs:write"), host), false);
  assert.equal(maySuspend(all, host), true);
  assert.equal(maySuspend(all, { ...host, schedule: null }), false, "nothing to suspend");
});

test("a job and a server's task go to their own routes", () => {
  const job = { id: "job_1", resource_id: "res_1", name: "nightly", scope: "resource" };
  const task = { id: "job_2", resource_id: "tgt_1", name: "engine.prune", scope: "server-task" };
  assert.deepEqual(runNowRequest(job, "k"), { path: "/v1/jobs/job_1/trigger", body: { key: "k" } });
  assert.deepEqual(runNowRequest(task, "k"), {
    path: "/v1/jobs/servers/tgt_1/tasks/engine.prune/trigger",
    body: {},
  });
  assert.equal(suspendRequest(job, true).path, "/v1/jobs/job_1/suspend");
  assert.equal(suspendRequest(job, false).path, "/v1/jobs/job_1/resume");
  assert.deepEqual(suspendRequest(task, false), {
    path: "/v1/jobs/servers/tgt_1/tasks/engine.prune",
    body: { suspended: false },
  });
});

test("only a run that goes and has a program can be stopped", () => {
  assert.equal(stoppable({ status: "running", program_id: "prg_1" }), true);
  assert.equal(stoppable({ status: "pending", program_id: "prg_1" }), true);
  assert.equal(stoppable({ status: "succeeded", program_id: "prg_1" }), false);
  assert.equal(stoppable({ status: "running", program_id: null }), false);
});

test("a job reads as suspended before failing, and as active only with a schedule", () => {
  const job = {
    schedule: "@daily",
    suspended: false,
    suspend_reason: null,
    consecutive_failures: 0,
  };
  assert.equal(jobState(job).label, "Active");
  assert.equal(jobState({ ...job, schedule: null }).label, "On demand");
  assert.equal(jobState({ ...job, consecutive_failures: 1 }).label, "Failing");
  assert.equal(jobState({ ...job, consecutive_failures: 4 }).label, "Failing, 4 in a row");
  assert.equal(
    jobState({ ...job, consecutive_failures: 4, suspended: true, suspend_reason: "auto_disabled" })
      .label,
    "Suspended after failures",
  );
  assert.equal(jobState({ ...job, suspended: true }).label, "Suspended");
});

test("a run says how long it took and why it ended", () => {
  const took = (ms) =>
    runDuration({
      started_at: "2026-12-01T00:00:00.000Z",
      ended_at: new Date(Date.UTC(2026, 11, 1) + ms).toISOString(),
    });
  assert.deepEqual([400, 42_000, 59_700, 180_000, 185_000, 7_200_000, 7_440_000].map(took), [
    "0.4 s",
    "42 s",
    "1 min",
    "3 min",
    "3 min 5 s",
    "2 h",
    "2 h 4 min",
  ]);
  assert.equal(runDuration({ started_at: "2026-12-01T00:00:00Z", ended_at: null }), null);
  assert.equal(
    reasonWords({ reason: "oom", error: null }),
    "It ran out of memory and was stopped.",
  );
  assert.equal(reasonWords({ reason: "oom", error: "killed" }), "killed");
  assert.equal(reasonWords({ reason: "completed", error: null }), null);
  assert.equal(reasonWords({ reason: "constructor", error: null }), null);
});

test("an instant reads in the zone asked for, and as itself in an unknown one", () => {
  assert.match(inZone("2026-12-02T01:00:00Z", "Europe/Berlin"), /\b0?2[:.]00/);
  assert.equal(inZone("2026-12-02T01:00:00Z", "No/Where"), "2026-12-02T01:00:00.000Z");
  assert.equal(inZone("soon", "UTC"), "soon");
});

test("a first page read again joins the older pages without a gap or a row that is gone", () => {
  const rows = (...ids) => ids.map((id) => ({ id }));
  const ids = (list) => list.map((r) => r.id).join("");
  const held = rows("e", "d", "c", "b", "a");
  // A new row pushed `d` off the first page; `e` is gone from it: deleted, or in the filter no more.
  assert.equal(ids(joinPages({ rows: rows("f", "d"), next: "d" }, held)), "fdcba");
  assert.equal(ids(joinPages({ rows: rows("f", "e"), next: "e" }, held)), "fedcba");
  // No page after the first: what was held below it is gone.
  assert.equal(ids(joinPages({ rows: rows("b"), next: null }, held)), "b");
  assert.equal(ids(joinPages({ rows: [], next: null }, held)), "");
  // A row held twice counts as it was last read.
  const [, last] = joinPages({ rows: rows("z"), next: "z" }, [
    { id: "a", n: 1 },
    { id: "a", n: 2 },
  ]);
  assert.deepEqual(last, { id: "a", n: 2 });
});

test("a host task's name follows the server's rule", () => {
  for (const good of ["a", "rotate-logs", `a${"b".repeat(40)}`])
    assert.ok(validTaskName(good), good);
  for (const bad of ["", "1a", "A", "a_b", "engine.prune", `a${"b".repeat(41)}`]) {
    assert.ok(!validTaskName(bad), bad);
  }
});
