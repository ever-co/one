#!/usr/bin/env node
// Refreshes the vendored view-kit contract (rule R72) from a checkout of ever-co/zero:
//
//   node scripts/sync-kit.mjs ../zero
//
// It reads `packages/plugins/ui/src/render/kit/catalog.ts` (the framework's own `NODE_KINDS` and
// catalog version, without building Zero) and writes `crates/plugins/surfaces/fixtures/kit.json`.
// The Rust validator and the web renderer each test their node list against that file, so a kit
// bump fails CI until both follow it.
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

const zero = resolve(process.argv[2] ?? "../zero");
const relative = "packages/plugins/ui/src/render/kit/catalog.ts";
const source = readFileSync(join(zero, relative), "utf8");

const list = source.match(/export const NODE_KINDS = \[([\s\S]*?)\] as const;/);
if (!list) throw new Error(`no NODE_KINDS array in ${relative}`);
const nodeKinds = [...list[1].matchAll(/'([^']+)'|"([^"]+)"/g)].map((m) => m[1] ?? m[2]);
// The catalog object's own `version: '…'` (the interface above it declares `version: string`).
const version = source.match(/\bversion: '(\d+\.\d+\.\d+[^']*)'/)?.[1];
if (!version) throw new Error(`no catalog version in ${relative}`);
const commit = execFileSync("git", ["-C", zero, "log", "-1", "--format=%h", "--", relative], {
  encoding: "utf8",
}).trim();

const fixture = {
  source: `ever-co/zero ${relative}`,
  commit,
  kit: "@ever-zero/plugin-ui",
  version,
  nodeKinds,
};
const out = resolve("crates/plugins/surfaces/fixtures/kit.json");
writeFileSync(out, `${JSON.stringify(fixture, null, 2)}\n`);
console.log(`kit ${version}: ${nodeKinds.length} node kinds from ${commit} -> ${out}`);
