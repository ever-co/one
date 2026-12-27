// The status-colour check (spec 046): a state is shown with the kit's `StatusChip` (one vocabulary,
// six tones), never with a `Badge` whose tone a page computes. `<Badge tone="primary">` (a fixed
// tone for a fixed fact) is fine; `<Badge tone={…}>` is the pattern this catches. Files that had it
// when the check came are listed in `tools/status-colours-baseline.json` with their count: a file
// may not gain one, and a new file may not have any. When a file loses some, lower its count in the
// baseline.
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";

const root = join(import.meta.dirname, "..");
const baselinePath = join(root, "tools", "status-colours-baseline.json");
const baseline = JSON.parse(readFileSync(baselinePath, "utf8"));

/** `<Badge … tone={expression}` where the expression is not a string literal. */
const COMPUTED = /<Badge\b[^>]*?\btone=\{(?!\s*"[^"]*"\s*\})/gs;

function* tsx(dir) {
  for (const name of readdirSync(dir)) {
    if (name === "node_modules" || name === "dist") continue;
    const path = join(dir, name);
    if (statSync(path).isDirectory()) yield* tsx(path);
    else if (name.endsWith(".tsx") && !name.endsWith(".test.tsx")) yield path;
  }
}

const found = {};
for (const dir of ["packages/plugins", "packages/shell"]) {
  for (const file of tsx(join(root, dir))) {
    const count = (readFileSync(file, "utf8").match(COMPUTED) ?? []).length;
    if (count > 0) found[relative(root, file).replaceAll("\\", "/")] = count;
  }
}

const worse = Object.entries(found).filter(([file, n]) => n > (baseline[file] ?? 0));
const better = Object.entries(baseline).filter(([file, n]) => (found[file] ?? 0) < n);

for (const [file, n] of better) {
  console.log(`${file}: ${found[file] ?? 0} computed Badge tones (baseline ${n}); lower its line.`);
}
if (worse.length > 0) {
  for (const [file, n] of worse) {
    console.error(`${file}: ${n} computed Badge tones, baseline ${baseline[file] ?? 0}.`);
  }
  console.error(
    "\nShow a state with StatusChip (domain + state, or tone + label from status-vocabulary.ts), not a Badge with a computed tone.",
  );
  process.exit(1);
}
console.log(
  `Status colours: ${Object.values(found).reduce((a, b) => a + b, 0)} computed Badge tones left in ${Object.keys(found).length} files, none new.`,
);
