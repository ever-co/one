#!/usr/bin/env node
// Refreshes the vendored console v2 slash-command set (spec 008) from a checkout of ever-co/zero:
//
//   node scripts/sync-console-commands.mjs ../zero
//
// It reads the framework's own grouped set (`SlashCommandSet` in
// `apps/cli/src/console/contracts-v2.ts`) and writes
// `packages/plugins/console/src/commands.json`. The console page's palette offers exactly this
// set, plus the session's MCP prompts, so it matches the local console.
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join, resolve } from "node:path";

const zero = resolve(process.argv[2] ?? "../zero");
const relative = "apps/cli/src/console/contracts-v2.ts";
const source = readFileSync(join(zero, relative), "utf8");

const set = source.match(/export interface SlashCommandSet \{([\s\S]*?)\n\}/);
if (!set) throw new Error(`no SlashCommandSet in ${relative}`);
const groups = {};
for (const group of ["teach", "direct", "inspect", "operate"]) {
  const list = set[1].match(new RegExp(`readonly ${group}: readonly \\[([\\s\\S]*?)\\];`));
  if (!list) throw new Error(`no ${group} group in ${relative}`);
  groups[group] = [...list[1].matchAll(/"(\/[a-z-]+)"/g)].map((m) => m[1]);
}
const commit = execFileSync("git", ["-C", zero, "log", "-1", "--format=%h", "--", relative], {
  encoding: "utf8",
}).trim();

const out = resolve("packages/plugins/console/src/commands.json");
writeFileSync(
  out,
  `${JSON.stringify({ source: `ever-co/zero ${relative}`, commit, groups }, null, 2)}\n`,
);
const biome = createRequire(import.meta.url).resolve("@biomejs/biome/bin/biome");
execFileSync(process.execPath, [biome, "format", "--write", out], { stdio: "ignore" });
const count = Object.values(groups).reduce((n, g) => n + g.length, 0);
console.log(`console commands: ${count} in 4 groups from ${commit} -> ${out}`);
