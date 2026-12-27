#!/usr/bin/env node
// npm advisories for what ships (spec 007 T14): `pnpm audit` over the production dependency tree,
// failing on a high or critical advisory that reaches anything but the docs site. The docs site
// (`apps/docs`) is a static build with its own image; its advisories are listed as warnings so they
// stay visible, but they never reach the app or the server.
//
// Run it after `pnpm install`. Each advisory's dependency paths come from its findings (filled
// from the installed tree) and from the audit's `actions[].resolves[]`; an advisory with no path
// at all cannot be placed, so it counts as reaching what ships. The check fails closed: an audit
// that answers no report fails it, unless NPM_AUDIT_ALLOW_UNAVAILABLE=1 says a registry outage
// may pass.
//
//   node tools/npm-audit.mjs            # audit, exit 1 on a high/critical advisory outside apps/docs
//   node tools/npm-audit.mjs --self-test

import { execFileSync } from "node:child_process";

const FAIL_AT = new Set(["high", "critical"]);

/**
 * Whether an audit path starts in the docs site. pnpm writes the importer as `apps/docs`,
 * `apps\docs` or `apps__docs`, with or without spaces around `>`.
 */
export function docsOnly(path) {
  const root = path.split(">")[0].trim().replaceAll("\\", "/").replaceAll("__", "/");
  return root === "apps/docs";
}

/** Every dependency path the report gives for each advisory id. */
function pathsById(report) {
  const paths = new Map();
  const add = (id, path) => {
    if (typeof path !== "string" || path === "") return;
    const key = String(id);
    if (!paths.has(key)) paths.set(key, []);
    paths.get(key).push(path);
  };
  for (const [id, advisory] of Object.entries(report.advisories ?? {})) {
    for (const finding of advisory.findings ?? []) {
      for (const path of finding.paths ?? []) add(advisory.id ?? id, path);
    }
  }
  for (const action of report.actions ?? []) {
    for (const resolve of action.resolves ?? []) add(resolve.id, resolve.path);
  }
  return paths;
}

/** The advisories that fail the check, and the ones only the docs site reaches. */
export function classify(report) {
  const failing = [];
  const docs = [];
  const paths = pathsById(report);
  for (const [id, advisory] of Object.entries(report.advisories ?? {})) {
    const reaches = paths.get(String(advisory.id ?? id)) ?? [];
    const line = `${advisory.severity} ${advisory.module_name} ${advisory.vulnerable_versions} (${advisory.github_advisory_id ?? advisory.id ?? id}): ${advisory.title}`;
    if (reaches.length > 0 && reaches.every(docsOnly)) {
      docs.push(line);
    } else if (FAIL_AT.has(advisory.severity)) {
      failing.push(line);
    }
  }
  return { failing, docs };
}

/** A report `pnpm audit --json` really produced (not an error body or nothing). */
export function isReport(report) {
  return (
    report !== null &&
    typeof report === "object" &&
    typeof report.advisories === "object" &&
    report.advisories !== null &&
    typeof report.metadata === "object"
  );
}

function selfTest() {
  const report = {
    metadata: { vulnerabilities: {} },
    // pnpm 9 without an installed tree: the paths only in `actions[].resolves[]`, as `apps__docs>…`.
    actions: [{ resolves: [{ id: 1, path: "apps__docs>@docusaurus/core>tinypool" }] }],
    advisories: {
      1: {
        id: 1,
        severity: "critical",
        module_name: "tinypool",
        vulnerable_versions: "<2.1.2",
        title: "docs only, from actions",
        findings: [{ paths: [] }],
      },
      2: {
        id: 2,
        severity: "high",
        module_name: "evil",
        vulnerable_versions: "<1",
        title: "reaches the app",
        findings: [{ paths: ["apps/docs > evil@0.1", "apps/app > evil@0.1"] }],
      },
      3: {
        id: 3,
        severity: "moderate",
        module_name: "meh",
        vulnerable_versions: "<1",
        title: "below the bar",
        findings: [{ paths: ["packages/kit/ui > meh@0.1"] }],
      },
      4: {
        id: 4,
        severity: "high",
        module_name: "nowhere",
        vulnerable_versions: "<1",
        title: "no path at all",
        findings: [{ paths: [] }],
      },
      5: {
        id: 5,
        severity: "critical",
        module_name: "serialize-javascript",
        vulnerable_versions: "<7",
        title: "docs only, from an installed tree on Windows",
        findings: [{ paths: ["apps\\docs > @docusaurus/core@3 > serialize-javascript@6"] }],
      },
    },
  };
  const { failing, docs } = classify(report);
  const names = (lines) => lines.map((l) => l.split(" ")[1]).sort();
  const ok =
    JSON.stringify(names(failing)) === JSON.stringify(["evil", "nowhere"]) &&
    JSON.stringify(names(docs)) === JSON.stringify(["serialize-javascript", "tinypool"]) &&
    isReport(report) &&
    !isReport({ error: { code: "ERR_PNPM_AUDIT_BAD_RESPONSE" } }) &&
    !isReport(null);
  if (!ok) {
    console.error("self-test failed", { failing, docs });
    process.exit(1);
  }
  console.log("npm-audit self-test: ok");
}

function main() {
  let out = "";
  try {
    out = execFileSync("pnpm", ["audit", "--prod", "--json"], {
      encoding: "utf8",
      maxBuffer: 64 * 1024 * 1024,
      shell: process.platform === "win32",
    });
  } catch (e) {
    // `pnpm audit` exits non-zero whenever it finds anything; the JSON is still on stdout.
    out = typeof e.stdout === "string" ? e.stdout : "";
  }
  let report = null;
  try {
    report = JSON.parse(out);
  } catch {
    report = null;
  }
  if (!isReport(report)) {
    const why = "npm-audit: the audit answered no report (registry unreachable?)";
    // biome-ignore lint/suspicious/noUndeclaredEnvVars: a CI switch for this script, not a turbo task input
    if (process.env.NPM_AUDIT_ALLOW_UNAVAILABLE === "1") {
      console.warn(`${why}; allowed by NPM_AUDIT_ALLOW_UNAVAILABLE, nothing checked`);
      return;
    }
    console.error(`${why}; set NPM_AUDIT_ALLOW_UNAVAILABLE=1 to let an outage pass`);
    process.exit(1);
  }
  const { failing, docs } = classify(report);
  for (const line of docs) console.warn(`npm-audit (docs site only): ${line}`);
  if (failing.length > 0) {
    for (const line of failing) console.error(`npm-audit: ${line}`);
    console.error(`npm-audit: ${failing.length} high or critical advisories reach what ships`);
    process.exit(1);
  }
  console.log(
    `npm-audit: no high or critical advisory reaches what ships (${docs.length} docs-only)`,
  );
}

if (process.argv.includes("--self-test")) selfTest();
else main();
