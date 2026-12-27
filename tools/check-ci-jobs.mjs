#!/usr/bin/env node
/**
 * The jobs of `.github/workflows/ci.yml` are exactly the ones listed here.
 *
 * A CI system that starts the jobs one by one, or a branch rule that requires them, knows each job by
 * its name: a job that is renamed or added there is skipped without a word on the pull request. So the
 * names are written down here as well, and a new or renamed job fails this check until the list, and
 * whatever else names the jobs, has been changed on purpose.
 *
 *   node tools/check-ci-jobs.mjs              check the workflow
 *   node tools/check-ci-jobs.mjs --self-test  prove the check can fail
 */
import { readFileSync } from "node:fs";

const STARTED = [
  "e2e",
  "e2e-roles",
  "gateway-suite",
  "lint",
  "node-sandbox",
  "s3-sandbox",
  "server-features",
  "unit-core",
  "unit-plugins",
  "web",
];

/** The names under the workflow's top-level `jobs:` key. */
function jobsOf(workflow) {
  const lines = workflow.split(/\r?\n/);
  const start = lines.indexOf("jobs:");
  if (start < 0) {
    return [];
  }
  const names = [];
  for (const line of lines.slice(start + 1)) {
    if (/^\S/.test(line) && !line.startsWith("#")) {
      break;
    }
    const name = /^ {2}([A-Za-z0-9_-]+):\s*(#.*)?$/.exec(line)?.[1];
    if (name) {
      names.push(name);
    }
  }
  return names.sort();
}

/** What is wrong, one line each. */
function problems(workflow) {
  const found = jobsOf(workflow);
  return [
    ...found
      .filter((job) => !STARTED.includes(job))
      .map((job) => `\`${job}\` is in ci.yml, but not in this list`),
    ...STARTED.filter((job) => !found.includes(job)).map(
      (job) => `\`${job}\` is in this list, but ci.yml has no such job`,
    ),
  ];
}

function selfTest() {
  const good = `on:\n  push:\njobs:\n${STARTED.map((job) => `  ${job}:\n    steps:\n      - run: x\n`).join("\n")}`;
  const cases = [
    ["the right jobs", good, 0],
    ["one more job", `${good}\n  fuzz:\n    steps: []\n`, 1],
    ["one job less", good.replace("  web:\n", "  # web\n"), 1],
    ["a renamed job", good.replace("  lint:\n", "  checks:\n"), 2],
    ["no jobs at all", "on:\n  push:\n", STARTED.length],
  ];
  for (const [name, workflow, expected] of cases) {
    const got = problems(workflow).length;
    if (got !== expected) {
      console.error(`self-test: ${name}: ${got} problems, expected ${expected}`);
      process.exit(1);
    }
  }
  console.log(`self-test: ${cases.length} cases passed`);
}

if (process.argv.includes("--self-test")) {
  selfTest();
} else {
  const wrong = problems(
    readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8"),
  );
  for (const line of wrong) {
    console.error(line);
  }
  if (wrong.length > 0) {
    console.error(
      "Change STARTED in tools/check-ci-jobs.mjs, and the branch rules or CI settings that name the jobs.",
    );
    process.exit(1);
  }
  console.log(`${STARTED.length} jobs, all of them listed`);
}
