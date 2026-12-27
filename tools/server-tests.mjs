#!/usr/bin/env node
/**
 * Runs the server's tests as several processes at once, each on a PostgreSQL server of its own.
 *
 *   node tools/server-tests.mjs [--shards 4] [--filter e2e] [--skip e2e::platform]
 *                               [--max-connections 100] [--self-test]
 *
 * # Why
 *
 * The end-to-end tests of one process share a database, and with it one job queue, one outbox and
 * one transaction horizon: an app's boot drains every parallel test's events, a consumer waits for
 * its lock and for every older transaction. So one process spends its time waiting (900 tests took
 * 29 minutes at 2 to 4 cores), and more test apps at once only lengthen the queue. Processes that
 * share nothing do not wait for each other. A server each, not a database each: the horizon is the
 * whole server's.
 *
 * # What it promises
 *
 * Every test the binary lists (after `--filter` and `--skip`) runs exactly once. The list comes from
 * the binary itself, each process is asked for its share by exact name, and the run fails when a
 * process reports another number of tests than it was given, as it does when a test fails. Nothing
 * is tried again.
 *
 * Needs `docker`. The environment (`ONE_E2E_APPS_AT_ONCE`, `ONE_E2E_DB_ROLES`, ...) reaches every
 * process; `DATABASE_URL` and the temporary directory are each process's own.
 *
 * Run with `--self-test` to prove it can fail.
 */
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { parseArgs } from "node:util";

const TEST = ["test", "-p", "ever-one-server", "--bin", "ever-one"];
// The image of ci.yml's `services:`, by the same digest: a job pulls it once for both. Refresh it
// with ci.yml's pins, from `docker buildx imagetools inspect postgres:17-alpine`.
const IMAGE =
  "postgres:17-alpine@sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325";

/** The test names in what `--list --format terse` prints (`path::to::test: test`). */
export function listed(output) {
  return output
    .split(/\r?\n/)
    .map((line) => /^(\S+): test$/.exec(line)?.[1])
    .filter((name) => name !== undefined);
}

/** `names` dealt out in turn, so a module's tests (neighbours in the list) go to every share. */
export function dealt(names, shards) {
  const shares = Array.from({ length: shards }, () => []);
  for (const [n, name] of names.entries()) shares[n % shards].push(name);
  return shares.filter((share) => share.length > 0);
}

/** The counts of a `test result:` line, or `undefined` for any other line. */
export function result(line) {
  const m = /^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored;/.exec(line);
  if (!m) return undefined;
  return { ok: m[1] === "ok", passed: Number(m[2]), failed: Number(m[3]), ignored: Number(m[4]) };
}

/** Why a process that was given `count` tests did not pass, or `undefined` when it did. */
export function problem(count, code, seen) {
  if (!seen) return `ended with ${code} and no result`;
  const ran = seen.passed + seen.failed + seen.ignored;
  if (ran !== count) return `ran ${ran} of its ${count} tests`;
  if (!seen.ok || seen.failed > 0) return `${seen.failed} failed`;
  if (code !== 0) return `ended with ${code}`;
  return undefined;
}

function selfTest() {
  const checks = [];
  const check = (what, ok) => checks.push([what, ok]);
  const names = listed("a::one: test\nb::two: test\r\nc: bench\n\n2 tests, 1 benchmark\nd: test\n");
  check("lists tests only", names.join() === "a::one,b::two,d");
  const many = Array.from({ length: 10 }, (_, n) => `t${n}`);
  const shares = dealt(many, 4);
  check("deals every test once", shares.flat().sort().join() === [...many].sort().join());
  check("deals evenly", shares.map((s) => s.length).join() === "3,3,2,2");
  check("makes no empty share", dealt(["a"], 4).length === 1);
  const good = result("test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 9 filtered out");
  const bad = result("test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 9 filtered");
  check("reads a result", good.ok && good.passed === 2 && good.ignored === 1);
  check("reads no result elsewhere", result("test a::result ... ok") === undefined);
  check("passes a whole share", problem(3, 0, good) === undefined);
  check("fails a missing test", problem(4, 0, good) === "ran 3 of its 4 tests");
  check("fails a failed test", problem(3, 101, bad) === "1 failed");
  check("fails a process without a result", problem(3, 101, undefined) !== undefined);
  check("fails a process that ends badly", problem(3, 1, good) === "ended with 1");
  const wrong = checks.filter(([, ok]) => !ok).map(([what]) => what);
  if (wrong.length > 0) throw new Error(`self-test: ${wrong.join("; ")}`);
  console.log(`server-tests self-test: ${checks.length} checks passed`);
}

const docker = (...args) => execFileSync("docker", args, { encoding: "utf8" }).trim();

/** Starts a PostgreSQL server called `name` and returns its URL once it answers. */
async function postgres(name, maxConnections) {
  docker(
    ...["run", "-d", "--name", name, "-p", "127.0.0.1::5432"],
    ...["-e", "POSTGRES_USER=one", "-e", "POSTGRES_PASSWORD=one", "-e", "POSTGRES_DB=one"],
    // Nothing here outlives its container, so no commit waits for the node's disk, which other
    // builds share.
    ...[IMAGE, "-c", `max_connections=${maxConnections}`, "-c", "fsync=off"],
    ...["-c", "full_page_writes=off"],
  );
  // Over TCP: while the image sets its database up, the server answers on its socket only.
  const ready = ["exec", name, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "one", "-d", "one"];
  for (let tries = 0; spawnSync("docker", ready).status !== 0; tries++) {
    if (tries >= 120) throw new Error(`${name} did not answer within 2 minutes`);
    await new Promise((resolve) => setTimeout(resolve, 1000));
  }
  const port = /:(\d+)$/m.exec(docker("port", name, "5432/tcp"))[1];
  return `postgres://one:one@127.0.0.1:${port}/one`;
}

/** Runs `names` in one process and returns what went wrong, if anything. */
async function run(tag, names, env) {
  const started = Date.now();
  const child = spawn("cargo", [...TEST, "--", "--exact", ...names], {
    env: { ...process.env, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let seen;
  const follow = async (stream) => {
    for await (const line of createInterface({ input: stream })) {
      // Colours come before the words, so the result is read without them.
      // biome-ignore lint/suspicious/noControlCharactersInRegex: that is what a colour is
      seen = result(line.replace(/\u001b\[[0-9;]*m/g, "")) ?? seen;
      console.log(`${tag} ${line}`);
    }
  };
  const ended = new Promise((resolve) => {
    child.on("error", (e) => resolve(e.message));
    child.on("close", (code, signal) => resolve(code ?? signal));
  });
  const [code] = await Promise.all([ended, follow(child.stdout), follow(child.stderr)]);
  const minutes = ((Date.now() - started) / 60_000).toFixed(1);
  const wrong = problem(names.length, code, seen);
  return { wrong, line: `${tag} ${names.length} tests, ${minutes} min: ${wrong ?? "ok"}` };
}

async function main() {
  const { values } = parseArgs({
    options: {
      shards: { type: "string", default: "4" },
      filter: { type: "string", multiple: true, default: [] },
      skip: { type: "string", multiple: true, default: [] },
      "max-connections": { type: "string", default: "100" },
      "self-test": { type: "boolean", default: false },
    },
  });
  if (values["self-test"]) return selfTest();
  const shards = Number(values.shards);
  if (!Number.isInteger(shards) || shards < 1) throw new Error("--shards is a number from 1");

  const inherit = { stdio: ["ignore", "inherit", "inherit"] };
  execFileSync("cargo", [...TEST, "--no-run"], inherit);
  const chosen = [...values.filter, ...values.skip.flatMap((s) => ["--skip", s])];
  const names = listed(
    execFileSync("cargo", [...TEST, "--", "--list", "--format", "terse", ...chosen], {
      encoding: "utf8",
      maxBuffer: 64 * 1024 * 1024,
      stdio: ["ignore", "pipe", "inherit"],
    }),
  );
  if (names.length === 0) throw new Error("the binary lists no test to run");
  const shares = dealt(names, shards);
  console.log(`${names.length} tests in ${shares.length} processes`);

  const scratch = mkdtempSync(join(tmpdir(), "server-tests-"));
  const servers = shares.map((_, n) => `server-tests-${process.pid}-${n + 1}`);
  const remove = () => {
    for (const name of servers) spawnSync("docker", ["rm", "-f", "-v", name], { stdio: "ignore" });
    rmSync(scratch, { recursive: true, force: true });
  };
  for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => {
      remove();
      process.exit(1);
    });
  }
  try {
    const ends = await Promise.all(
      shares.map(async (share, n) => {
        const url = await postgres(servers[n], values["max-connections"]);
        const temp = mkdtempSync(join(scratch, `${n + 1}-`));
        const env = { DATABASE_URL: url, TMPDIR: temp, TEMP: temp, TMP: temp };
        return run(`[${n + 1}/${shares.length}]`, share, env);
      }),
    );
    for (const { line } of ends) console.log(line);
    if (ends.some(({ wrong }) => wrong !== undefined)) process.exitCode = 1;
  } finally {
    remove();
  }
}

await main();
