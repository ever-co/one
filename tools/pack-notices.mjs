/** Attach the project notices without writing generated files into src. */
import { copyFileSync, lstatSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const dist = join(process.cwd(), "dist");
mkdirSync(dist, { recursive: true });
if (!lstatSync(dist).isDirectory()) throw new Error("Expected a regular dist directory.");

for (const name of ["NOTICE", "CREDITS.md"]) {
  const source = join(root, name);
  const target = join(dist, name);
  const prior = lstatSync(target, { throwIfNoEntry: false });
  if (prior) {
    if (!prior.isFile() || prior.nlink !== 1) {
      throw new Error(`Expected a regular, unlinked file at ${target}`);
    }
    if (readFileSync(source).equals(readFileSync(target))) continue;
  }
  copyFileSync(source, target);
}
