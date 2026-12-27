#!/usr/bin/env node
/**
 * The app gateway decides the same as WebAssembly as it does natively (spec 088, decision 4, A-H67-1).
 *
 * The example `traces` of `ever-one-app-gateway-core` runs every scene and prints what crossed the border
 * of the core. `tests/scenes.rs` compares the native run with `fixtures/traces`; this runs the
 * WebAssembly build of the same example and compares it with the same files, byte for byte.
 *
 *   cargo build -p ever-one-app-gateway-core --example traces --target wasm32-wasip1
 *   node tools/check-gateway-traces.mjs              run it and compare
 *   node tools/check-gateway-traces.mjs --self-test  prove the comparison can fail
 */
import { closeSync, mkdtempSync, openSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { WASI } from "node:wasi";

const MODULE = join(
  // biome-ignore lint/suspicious/noUndeclaredEnvVars: a setting of cargo, which no task of turbo reads
  process.env.CARGO_TARGET_DIR ?? "target",
  "wasm32-wasip1/debug/examples/traces.wasm",
);
const RECORD = "crates/app-gateway-core/fixtures/traces";

/** What the module prints. */
async function run(path) {
  const folder = mkdtempSync(join(tmpdir(), "gateway-traces-"));
  const out = join(folder, "out.jsonl");
  const stdout = openSync(out, "w");
  try {
    const wasi = new WASI({ version: "preview1", args: ["traces"], env: {}, stdout });
    const module = await WebAssembly.compile(readFileSync(path));
    const code = wasi.start(await WebAssembly.instantiate(module, wasi.getImportObject()));
    if (code) throw new Error(`the module ended with ${code}`);
    return readFileSync(out, "utf8");
  } finally {
    closeSync(stdout);
    rmSync(folder, { recursive: true, force: true });
  }
}

/** The scenes of one output, by name. Each begins with a line `{"scene":"…"}`. */
function scenes(output) {
  const found = new Map();
  let lines;
  for (const line of output.split("\n")) {
    const name = /^\{"scene":"([^"]+)"\}$/.exec(line)?.[1];
    if (name) {
      lines = [];
      found.set(name, lines);
    } else if (line) lines.push(line);
  }
  return new Map([...found].map(([name, lines]) => [name, `${lines.join("\n")}\n`]));
}

/** Where the two differ, a line for each scene. */
function differences(ran, recorded) {
  const problems = [];
  for (const name of new Set([...ran.keys(), ...recorded.keys()])) {
    const [is, was] = [ran.get(name), recorded.get(name)];
    if (is === was) continue;
    if (is === undefined || was === undefined) {
      problems.push(`${name}: only ${is === undefined ? "on record" : "in the WebAssembly run"}`);
      continue;
    }
    const [a, b] = [is.split("\n"), was.split("\n")];
    const at = a.findIndex((line, i) => line !== b[i]);
    problems.push(`${name}, line ${at + 1}:\n  native ${b[at]}\n  wasm   ${a[at]}`);
  }
  return problems;
}

function selfTest() {
  const record = new Map([
    ["a", "1\n2\n"],
    ["b", "3\n"],
  ]);
  const cases = [
    ['{"scene":"a"}\n1\n2\n{"scene":"b"}\n3\n', 0],
    ['{"scene":"a"}\n1\nX\n{"scene":"b"}\n3\n', 1],
    ['{"scene":"a"}\n1\n2\n', 1],
    ['{"scene":"a"}\n1\n{"scene":"b"}\n3\n{"scene":"c"}\n4\n', 2],
  ];
  for (const [output, wanted] of cases) {
    const found = differences(scenes(output), record).length;
    if (found !== wanted) throw new Error(`${found} differences instead of ${wanted} in ${output}`);
  }
  console.log(`gateway-traces self-test ok: ${cases.length} cases`);
}

if (process.argv.includes("--self-test")) {
  selfTest();
} else {
  const files = readdirSync(RECORD).filter((file) => file.endsWith(".jsonl"));
  const text = (file) => readFileSync(join(RECORD, file), "utf8").replaceAll("\r\n", "\n");
  const recorded = new Map(files.map((file) => [file.slice(0, -6), text(file)]));
  const ran = scenes(await run(MODULE));
  const problems = differences(ran, recorded);
  if (problems.length > 0 || ran.size === 0) {
    console.error(`The WebAssembly build decides otherwise:\n${problems.join("\n")}`);
    process.exit(1);
  }
  const lines = [...ran.values()].reduce((sum, text) => sum + text.split("\n").length - 1, 0);
  console.log(
    `gateway traces: ${ran.size} scenes, ${lines} lines, the same natively and as WebAssembly`,
  );
}
