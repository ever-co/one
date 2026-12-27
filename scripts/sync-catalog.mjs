#!/usr/bin/env node
// Refreshes the vendored framework catalogue (rule R83) from a checkout of ever-co/zero:
//
//   node scripts/sync-catalog.mjs ../zero
//
// Ever One keeps no catalogue of its own: the list of plugins and skills a project can add is
// `@ever-zero/catalog`'s, the table `0 add <name>` resolves through. This loads the catalogue's own
// modules (`resolve.ts`, `skills-catalog.ts`) without building Zero, reads each package's
// `package.json` for its description and the secret names it needs, and writes
// `crates/plugins/integrations/fixtures/catalog.json`. The integrations plugin embeds that file,
// and its tests check it against itself, so a catalogue bump is one reviewed diff.
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire, registerHooks } from "node:module";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const zero = resolve(process.argv[2] ?? "../zero");
const dir = "packages/plugins/catalog/src";

// Zero's sources import each other as `./x.js`; Node strips the types but does not map the
// extension, so a missing `.js` is retried as `.ts`.
registerHooks({
  resolve(specifier, context, next) {
    try {
      return next(specifier, context);
    } catch (error) {
      if (specifier.startsWith(".") && specifier.endsWith(".js")) {
        return next(`${specifier.slice(0, -3)}.ts`, context);
      }
      throw error;
    }
  },
});
const load = (file) => import(pathToFileURL(join(zero, dir, file)).href);
const { catalogPackageMap } = await load("resolve.ts");
const { listSkills } = await load("skills-catalog.ts");

// The alias table's own grouping (`// --- Deploy targets (§10; …) ---`), so the page groups the
// catalogue the way the framework does.
const source = readFileSync(join(zero, dir, "resolve.ts"), "utf8");
const groups = new Map();
let group = "Other";
for (const line of source.split(/\r?\n/)) {
  const header = line.match(/^\s*\/\/ --- (.+)$/);
  if (header) {
    group = header[1]
      .split(/[(:]| ---/)[0]
      .replace(/^(OPT-IN|Opt-in)\s+/, "")
      .replace(/^additional\s+/, "")
      .trim();
    group = group.charAt(0).toUpperCase() + group.slice(1);
    continue;
  }
  const alias = line.match(/^\s*'?([\w.-]+)'?:\s*'(@[^']+)'/);
  if (alias && !groups.has(alias[2])) groups.set(alias[2], group);
}
// "Render target" and "Render targets" are one group.
const names = new Set(groups.values());
for (const [pkg, g] of groups) if (names.has(`${g}s`)) groups.set(pkg, `${g}s`);
// The framework itself and the catalogue are listed so `0 add` resolves them, not to be added.
const NOT_ADDABLE = new Set(["Framework packages", "Catalog itself"]);

// Each package's manifest, wherever it lives in the monorepo.
const manifests = new Map();
for (const parent of ["packages", "packages/plugins"]) {
  for (const entry of readdirSync(join(zero, parent))) {
    const file = join(zero, parent, entry, "package.json");
    if (!existsSync(file)) continue;
    const pkg = JSON.parse(readFileSync(file, "utf8"));
    manifests.set(pkg.name, pkg);
  }
}

/** The first sentence, without spec references, short enough for a list. */
function summary(text) {
  const first = (text ?? "")
    .replace(/\s*\((?:spec |§|\d{3}[-\s]|FR-|TPR|NO )[^)]*\)/g, "")
    .split(/(?<=\.)\s/)[0]
    .trim()
    .replace(/\.$/, "");
  if (first.length <= 160) return first;
  const cut = first.slice(0, 159);
  return `${cut.slice(0, cut.lastIndexOf(" ")).replace(/[,;:\s—-]+$/, "")}…`;
}

const aliases = new Map();
for (const [alias, pkg] of Object.entries(catalogPackageMap())) {
  aliases.set(pkg, [...(aliases.get(pkg) ?? []), alias]);
}
const plugins = [...aliases.entries()]
  .map(([pkg, list]) => {
    const manifest = manifests.get(pkg);
    // The shortest alias is the one people type (`0 add openrouter`).
    const sorted = [...list].sort((a, b) => a.length - b.length || a.localeCompare(b));
    return {
      package: pkg,
      name: sorted[0],
      aliases: sorted,
      group: groups.get(pkg) ?? "Other",
      addable: !NOT_ADDABLE.has(groups.get(pkg)),
      description: summary(manifest?.description),
      secrets: manifest?.ever?.needs?.secrets ?? [],
    };
  })
  .sort((a, b) => a.package.localeCompare(b.package));

const skills = listSkills().map((s) => ({
  name: s.name,
  family: s.family,
  rank: s.rankTier,
  description: summary(s.description),
  when: s.everRank,
}));

// The checkout's own commit: the catalogue's tables and every package manifest it reads.
const commit = execFileSync("git", ["-C", zero, "rev-parse", "--short", "HEAD"], {
  encoding: "utf8",
}).trim();
const version = JSON.parse(
  readFileSync(join(zero, "packages/plugins/catalog/package.json"), "utf8"),
).version;

const fixture = {
  source: `ever-co/zero ${dir}`,
  commit,
  catalog: "@ever-zero/catalog",
  version,
  plugins,
  skills,
};
const out = resolve("crates/plugins/integrations/fixtures/catalog.json");
writeFileSync(out, `${JSON.stringify(fixture, null, 2)}\n`);
// The repository's formatter has the last word, so a rerun with nothing new is no diff.
const biome = createRequire(import.meta.url).resolve("@biomejs/biome/bin/biome");
execFileSync(process.execPath, [biome, "format", "--write", out], { stdio: "ignore" });
console.log(
  `catalog ${version}: ${plugins.length} packages, ${skills.length} skills from ${commit} -> ${out}`,
);
