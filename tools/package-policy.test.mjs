/** Spec 001 D19. No registry access, installation, build or credentials. */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  copyFileSync,
  globSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, sep } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const script = join(root, "tools", "pack-notices.mjs");

function checkCrate(pkg) {
  assert.deepEqual(pkg.publish, [], `${pkg.name} must disable Cargo publishing`);
}

test("all workspace crates opt out of publishing", () => {
  const metadata = JSON.parse(
    execFileSync(
      "cargo",
      ["metadata", "--offline", "--locked", "--format-version", "1", "--no-deps"],
      { cwd: root, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
    ),
  );
  assert.ok(metadata.packages.length > 0);
  assert.throws(() => checkCrate({ name: "fixture", publish: null }), /disable Cargo/);
  for (const pkg of metadata.packages) checkCrate(pkg);
});

function checkPackage(pkg, hook) {
  assert.equal(pkg.publishConfig?.access, "restricted", `${pkg.name} must stay restricted`);
  assert.equal(pkg.scripts?.prepack, hook, pkg.name);
  for (const doc of ["dist/NOTICE", "dist/CREDITS.md"]) {
    assert.ok(pkg.files?.includes(doc), `${pkg.name} is missing ${doc}`);
  }
}

test("distributed frontend packages are restricted and include project notices", () => {
  const patterns = ["apps/*/package.json", "packages/*/package.json", "packages/*/*/package.json"];
  const files = globSync(patterns, { cwd: root, exclude: ["**/node_modules/**"] });
  let count = 0;
  for (const file of files) {
    const pkg = JSON.parse(readFileSync(join(root, file), "utf8"));
    if (pkg.private) continue;
    const hook =
      "node " +
      relative(dirname(join(root, file)), script)
        .split(sep)
        .join("/");
    checkPackage(pkg, hook);
    count++;
  }
  assert.ok(count > 0);
  assert.throws(
    () => checkPackage({ name: "fixture", publishConfig: { access: "public" } }, "node"),
    /restricted/,
  );
});

test("prepack copies the root documents and refreshes changed credits", (t) => {
  const fixture = mkdtempSync(join(tmpdir(), "one-pack-"));
  t.after(() => rmSync(fixture, { recursive: true, force: true }));
  const target = join(fixture, "tools", "pack-notices.mjs");
  const cwd = join(fixture, "packages", "kit", "sample");
  mkdirSync(dirname(target));
  mkdirSync(cwd, { recursive: true });
  copyFileSync(script, target);
  writeFileSync(join(fixture, "NOTICE"), "Example notice\n");
  const run = () => execFileSync(process.execPath, [target], { cwd, stdio: "pipe" });
  assert.throws(run);
  for (const body of ["Initial credits\n", "Updated credits\n"]) {
    writeFileSync(join(fixture, "CREDITS.md"), body);
    run();
    run();
    for (const doc of ["NOTICE", "CREDITS.md"]) {
      assert.deepEqual(readFileSync(join(cwd, "dist", doc)), readFileSync(join(fixture, doc)));
    }
  }
});
