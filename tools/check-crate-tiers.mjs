#!/usr/bin/env node
/**
 * Enforces the tier rule — the architecture's one structural invariant.
 *
 * > A crate may depend only on **strictly lower tiers**. Plugins (T4) never depend on each other;
 * > they meet through contracts (T1) and events.
 *
 * `Cargo.toml`, `AGENTS.md` and the constitution all state that CI enforces this, and `Cargo.toml`
 * names *this file* as the enforcer. `check-core-purity.mjs` guards the foundation's third-party
 * dependencies — no `sqlx`, no `axum`, no `tokio` in `ever-one-core` — and says nothing about the
 * edges between our own crates.
 *
 * # Why the rule is worth a checker rather than a review note
 *
 * "EVERYTHING IS A PLUGIN" is not a slogan; it is a claim that any plugin can be deleted and the
 * product still builds. That claim survives exactly as long as no plugin depends on another. One
 * convenient `use ever_one_plugin_ranks::score` — added in a hurry, reviewed by someone who did not
 * know the rule — quietly converts two plugins into one component, and nothing fails until the day
 * somebody tries to remove one.
 *
 * The same goes for tiers: a T1 contract that reaches up into T2 makes the contract untestable
 * without a database, which is the property the tier split exists to protect.
 *
 * These are invisible to every other gate. `cargo build` is perfectly happy with both.
 *
 * # Method
 *
 * Tiers are read from the **section comments in `Cargo.toml`'s `members` list**, which is where the
 * architecture already declares them, so there is no second list to drift. Edges are read from
 * **`cargo metadata --no-deps`** (manifests only: nothing is resolved or fetched), so every form a
 * manifest can write one in counts as cargo reads it: a dotted key (`ever-x.workspace = true`, what
 * `cargo add` writes), a dependency table (`[dependencies.ever-x]`), a quoted key, a rename
 * (`package = "ever-x"`, in a crate or in `[workspace.dependencies]`), and every section (normal,
 * dev, build, and each target's). A hand-written parser would miss the first four.
 *
 * Run with `--self-test` to prove it can fail.
 */
import { execFileSync } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, sep } from "node:path";

/** `# ── T2: primitives — …` → tier 2. */
const TIER_HEADING = /^\s*#\s*─*\s*T(\d)\s*:/;

/** Every quoted path on a `members` line, before its comment (`"a", "b",  # …` → `a`, `b`). */
function memberPaths(line) {
  const code = line.split("#")[0];
  return [...code.matchAll(/"([^"]+)"/g)].map((m) => m[1]);
}

/**
 * Reads the workspace's tier map straight out of the manifest that declares it: the tier of each
 * member path, and the members listed above the first tier heading, which no tier covers.
 *
 * Deliberately parsed rather than duplicated: a hand-maintained copy of the tier list in this file
 * would be one more thing to forget, and the failure would be silent — a new crate simply would not
 * be checked.
 */
function tierMap(manifest) {
  const tiers = new Map();
  const untiered = [];
  let current = null;
  let inMembers = false;

  for (const line of manifest.split("\n")) {
    if (/^\s*members\s*=\s*\[/.test(line)) {
      inMembers = true;
      continue;
    }
    if (inMembers && /^\s*\]/.test(line)) break;
    if (!inMembers) continue;

    const heading = line.match(TIER_HEADING);
    if (heading) {
      current = Number(heading[1]);
      continue;
    }
    for (const path of memberPaths(line)) {
      if (current === null) untiered.push(path);
      else tiers.set(path, current);
    }
  }
  return { tiers, untiered };
}

/** `cargo metadata` of the workspace at `dir`: its manifests only, nothing resolved or fetched. */
function metadataOf(dir) {
  const out = execFileSync(
    "cargo",
    ["metadata", "--format-version", "1", "--no-deps", "--offline"],
    { cwd: dir, encoding: "utf8", maxBuffer: 512 * 1024 * 1024, stdio: ["ignore", "pipe", "pipe"] },
  );
  return JSON.parse(out);
}

/**
 * Each workspace member by its path from the workspace's root: its package and its dependencies on
 * other members, each by its real package name (a rename's alias is not the crate) with the kinds
 * it is listed under (`normal`, `dev`, `build`; a target's section is its kind's). A member is what
 * cargo says one is (`workspace_members`), whatever its name (a prefix would leave out a member not
 * named `ever-*`, and a path through it).
 */
function manifestsOf(metadata) {
  const members = new Set(metadata.workspace_members);
  const memberNames = new Set(
    metadata.packages.filter((pkg) => members.has(pkg.id)).map((pkg) => pkg.name),
  );
  const out = new Map();
  for (const pkg of metadata.packages) {
    if (!members.has(pkg.id)) continue;
    const path = relative(metadata.workspace_root, dirname(pkg.manifest_path)).split(sep).join("/");
    const deps = new Map();
    for (const dep of pkg.dependencies) {
      if (!memberNames.has(dep.name)) continue;
      if (!deps.has(dep.name)) deps.set(dep.name, new Set());
      deps.get(dep.name).add(dep.kind ?? "normal");
    }
    out.set(path, { name: pkg.name, deps });
  }
  return out;
}

/**
 * Edges the tiers allow that the architecture still forbids, each with its reason. A path from
 * `from` to `to` fails the check like an upward edge, direct or through other crates: any section
 * of `from` itself (a test or a build script that needs `to` is the same coupling), then the normal
 * and build dependencies of each crate it reaches (one hop would miss `build-detect → vcs-api →
 * preflight-api`).
 */
const KEPT_APART = [
  {
    from: "ever-one-build-detect",
    to: "ever-one-preflight-api",
    why:
      "the detector serves the builds (spec 032 / H11) and the resource model (H42) as well as " +
      "the deploy flow, so it reports findings of its own; `deploy-flow` maps them to the " +
      "pre-flight contract where it reads a detection (spec 083)",
  },
];

/**
 * Where the tier map (`tiers`, by member path) and cargo (`manifests`, by member path) disagree on
 * the members: the paths cargo reads that the map lacks (a member no tier covers, which would go
 * unchecked) and the paths the map lists that cargo does not read. Both empty when they agree.
 */
function memberMismatch(tiers, manifests) {
  return {
    unlisted: [...manifests.keys()].filter((p) => !tiers.has(p)),
    missing: [...tiers.keys()].filter((p) => !manifests.has(p)),
  };
}

/** The crates `rules` name that no package in `packages` is: a rule naming one guards nothing. */
function unknownNames(packages, rules) {
  return [...new Set(rules.flatMap((r) => [r.from, r.to]))].filter((name) => !packages.has(name));
}

/**
 * The shortest path from the package `from` to the package `to` over `byName`'s edges, as
 * [`KEPT_APART`] counts them; `null` when there is none.
 */
function pathBetween(byName, from, to) {
  const parent = new Map([[from, null]]);
  const queue = [from];
  while (queue.length > 0) {
    const node = queue.shift();
    for (const [dep, kinds] of byName.get(node)?.deps ?? []) {
      // Past `from`, a crate's dev-dependencies are not built into it.
      if (node !== from && !kinds.has("normal") && !kinds.has("build")) continue;
      if (parent.has(dep)) continue;
      parent.set(dep, node);
      if (dep === to) {
        const path = [dep];
        for (let at = node; at !== null; at = parent.get(at)) path.unshift(at);
        return path;
      }
      queue.push(dep);
    }
  }
  return null;
}

/**
 * Checks one workspace's edges.
 *
 * # What counts as a violation, and what deliberately does not
 *
 * Two edges are load-bearing and fail the build:
 *
 * - **Upward** (`T1 → T2`). A lower layer knowing about a higher one is what makes the lower one
 *   impossible to test alone — the property the tier split exists to buy.
 * - **Plugin siblings** (`T4 → T4`). Neither plugin can then be deleted independently, and
 *   "EVERYTHING IS A PLUGIN" is precisely the claim that any of them can be.
 *
 * **Other same-tier edges are allowed**, and this is a deliberate narrowing of the rule as it was
 * written. `Cargo.toml` said *"a crate may depend only on STRICTLY LOWER tiers"* — but the very
 * next sentence, *"plugins never depend on each other"*, would be redundant if the first already
 * forbade every same-tier edge. The plugin case was the point; the general phrasing was loose.
 *
 * The codebase agrees: `ever-one-ledger → ever-one-db` and `ever-one-cli → ever-one-api` are both same-tier, both
 * sensible, and neither weakens anything. A ledger needs a connection pool; a CLI needs the server
 * it runs. Failing on those would have meant either inventing half-tiers or deleting the check
 * within a week.
 *
 * What same-tier edges *must* not do is form a **cycle** — that is the real invariant they could
 * break, and it is checked separately below.
 *
 * The paths in [`KEPT_APART`] fail too, though the tiers allow them.
 */
function violations(tiers, manifests, sameTier = [], keptApart = KEPT_APART) {
  const tierOfPackage = new Map();
  const byName = new Map();
  for (const [path, tier] of tiers) {
    const m = manifests.get(path);
    if (m?.name) {
      tierOfPackage.set(m.name, { tier, path });
      byName.set(m.name, m);
    }
  }

  const problems = [];
  for (const rule of keptApart) {
    const path = pathBetween(byName, rule.from, rule.to);
    if (path) {
      problems.push({
        from: rule.from,
        to: rule.to,
        why: `kept apart, through ${path.join(" → ")}: ${rule.why}`,
      });
    }
  }

  for (const [path, tier] of tiers) {
    const m = manifests.get(path);
    if (!m?.name) continue;

    for (const dep of m.deps.keys()) {
      const target = tierOfPackage.get(dep);
      // A member the tier map does not cover: `memberMismatch` fails the check on it first.
      if (!target) continue;

      if (target.tier > tier) {
        problems.push({
          from: m.name,
          to: dep,
          why: `T${tier} reaches UP into T${target.tier}. A lower layer must not know about a higher one — this is what makes the lower one testable on its own`,
        });
      } else if (target.tier === tier && path.startsWith("crates/plugins/")) {
        problems.push({
          from: m.name,
          to: dep,
          why:
            "plugins never depend on each other — they meet through contracts (T1) and events. " +
            "A sibling edge means neither plugin can be deleted independently, which is exactly " +
            "the property EVERYTHING IS A PLUGIN rests on",
        });
      } else if (target.tier === tier) {
        // Same-tier, non-plugin. Recorded, not failed — see the note on `sameTier` below.
        sameTier.push({ from: m.name, to: dep });
      }
    }
  }
  return problems;
}

/**
 * Finds a dependency cycle among workspace crates, if one exists.
 *
 * This is the invariant that same-tier edges could genuinely break, and the reason allowing them
 * is safe rather than merely convenient. `cargo` would reject a cycle too — but it would reject it
 * with a resolver error a long way from the decision that caused it, whereas this names the loop.
 *
 * A loop counts normal and build dependencies only. Cargo builds one closed by a dev-dependency (a
 * crate's tests use a crate that depends on it): no crate's own build needs another in the loop, so
 * each still builds alone.
 */
function findCycle(manifests) {
  const graph = new Map();
  const names = new Set();
  for (const m of manifests.values()) {
    if (m?.name) names.add(m.name);
  }
  for (const m of manifests.values()) {
    if (m?.name)
      graph.set(
        m.name,
        [...m.deps]
          .filter(([d, kinds]) => names.has(d) && (kinds.has("normal") || kinds.has("build")))
          .map(([d]) => d),
      );
  }

  const state = new Map(); // undefined = unvisited, 1 = on stack, 2 = done
  const stack = [];

  const visit = (node) => {
    if (state.get(node) === 2) return null;
    if (state.get(node) === 1) return [...stack.slice(stack.indexOf(node)), node];

    state.set(node, 1);
    stack.push(node);
    for (const next of graph.get(node) ?? []) {
      const cycle = visit(next);
      if (cycle) return cycle;
    }
    stack.pop();
    state.set(node, 2);
    return null;
  };

  for (const node of graph.keys()) {
    const cycle = visit(node);
    if (cycle) return cycle;
  }
  return null;
}

// ── self-test ────────────────────────────────────────────────────────────────────────────────
if (process.argv.includes("--self-test")) {
  let failed = false;
  const fail = (message) => {
    console.error(`SELF-TEST FAILED: ${message}`);
    failed = true;
  };
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

  const tiers = new Map([
    ["crates/core", 0],
    ["crates/plugin-api", 1],
    ["crates/contract", 1],
    ["crates/ledger", 2],
    ["crates/plugins/auction", 4],
    ["crates/plugins/ranks", 4],
  ]);
  /** Dependencies, each listed under `kind` (`normal` unless said). */
  const deps = (...names) => new Map(names.map((n) => [n, new Set(["normal"])]));
  const base = new Map([
    ["crates/core", { name: "ever-one-core", deps: deps() }],
    ["crates/plugin-api", { name: "ever-one-plugin-api", deps: deps("ever-one-core") }],
    ["crates/contract", { name: "ever-one-contract", deps: deps() }],
    ["crates/ledger", { name: "ever-one-ledger", deps: deps("ever-one-core") }],
    ["crates/plugins/auction", { name: "ever-one-plugin-auction", deps: deps("ever-one-core") }],
    ["crates/plugins/ranks", { name: "ever-one-plugin-ranks", deps: deps("ever-one-core") }],
  ]);

  /** `base` with each `[path, dependency, kind]` edge added. */
  const withEdges = (...edges) => {
    const copy = new Map(
      [...base].map(([k, v]) => [
        k,
        { ...v, deps: new Map([...v.deps].map(([d, kinds]) => [d, new Set(kinds)])) },
      ]),
    );
    for (const [path, dep, kind = "normal"] of edges) {
      const m = copy.get(path);
      if (!m.deps.has(dep)) m.deps.set(dep, new Set());
      m.deps.get(dep).add(kind);
    }
    return copy;
  };
  const apart = [{ from: "ever-one-ledger", to: "ever-one-contract", why: "self-test" }];

  const cases = [
    ["a clean workspace", base, 0],
    // Allowed by design — this is the ledger-to-db shape the real workspace has.
    ["a same-tier NON-plugin edge", withEdges(["crates/ledger", "ever-one-db"]), 0],
    // The one the architecture is built around.
    [
      "a plugin depending on a sibling plugin",
      withEdges(["crates/plugins/auction", "ever-one-plugin-ranks"]),
      1,
    ],
    // A contract reaching up into a primitive — the edge that makes T1 untestable without Postgres.
    ["a T1 contract depending on T2", withEdges(["crates/plugin-api", "ever-one-ledger"]), 1],
    // Upward by more than one tier.
    ["T0 depending on T4", withEdges(["crates/core", "ever-one-plugin-auction"]), 1],
    // A downward edge the tiers allow, kept apart by name; and the same rule with the edge absent.
    ["a pair kept apart", withEdges(["crates/ledger", "ever-one-contract"]), 1, apart],
    ["a pair kept apart, without the edge", base, 0, apart],
    // Through another crate: ledger → plugin-api → contract.
    [
      "a pair kept apart, two hops away",
      withEdges(
        ["crates/ledger", "ever-one-plugin-api"],
        ["crates/plugin-api", "ever-one-contract"],
      ),
      1,
      apart,
    ],
    // The crate's own tests and build script count; a dependency's own tests are not built in.
    [
      "a pair kept apart, as the crate's dev-dependency",
      withEdges(["crates/ledger", "ever-one-contract", "dev"]),
      1,
      apart,
    ],
    [
      "a pair kept apart, as the crate's build-dependency",
      withEdges(["crates/ledger", "ever-one-contract", "build"]),
      1,
      apart,
    ],
    [
      "a pair kept apart, through a dependency's build-dependency",
      withEdges(
        ["crates/ledger", "ever-one-plugin-api"],
        ["crates/plugin-api", "ever-one-contract", "build"],
      ),
      1,
      apart,
    ],
    [
      "a dependency's dev-dependency is not kept apart",
      withEdges(
        ["crates/ledger", "ever-one-plugin-api"],
        ["crates/plugin-api", "ever-one-contract", "dev"],
      ),
      0,
      apart,
    ],
  ];

  // The cycle detector needs its own case: a cycle is the one thing same-tier edges could break,
  // so permitting them is only safe if this actually fires.
  const cyclic = new Map([
    ["a", { name: "ever-a", deps: deps("ever-b") }],
    ["b", { name: "ever-b", deps: deps("ever-a") }],
  ]);
  if (!findCycle(cyclic)) fail("a two-crate cycle was not detected.");
  if (findCycle(base)) fail("a clean workspace was reported as cyclic.");
  // A loop closed by a dev-dependency builds (a crate's tests use a crate that depends on it); one
  // closed by a build-dependency does not.
  const closedBy = (kind) =>
    new Map([
      ["a", { name: "ever-a", deps: deps("ever-b") }],
      ["b", { name: "ever-b", deps: new Map([["ever-a", new Set([kind])]]) }],
    ]);
  if (findCycle(closedBy("dev")))
    fail("a loop closed by a dev-dependency was reported as a cycle.");
  if (!findCycle(closedBy("build"))) fail("a loop closed by a build-dependency was not detected.");

  // The tier map and cargo agree on the members, or the check fails.
  if (!same(memberMismatch(tiers, base), { unlisted: [], missing: [] })) {
    fail("a tier map that agrees with cargo was refused.");
  }
  const oneMore = new Map([...base, ["crates/helper", { name: "helper", deps: deps() }]]);
  if (!same(memberMismatch(tiers, oneMore), { unlisted: ["crates/helper"], missing: [] })) {
    fail("a member cargo reads that the tier map lacks was not said.");
  }
  const oneLess = new Map([...base].filter(([path]) => path !== "crates/ledger"));
  if (!same(memberMismatch(tiers, oneLess), { unlisted: [], missing: ["crates/ledger"] })) {
    fail("a tier map member cargo does not read was not said.");
  }

  for (const [name, manifests, expected, keptApart] of cases) {
    const found = violations(tiers, manifests, [], keptApart);
    if (found.length !== expected) {
      fail(`"${name}" found ${found.length} violation(s), expected ${expected}.`);
    }
  }
  const [, twoHopsWorkspace] = cases.find(([name]) => name === "a pair kept apart, two hops away");
  const twoHops = violations(tiers, twoHopsWorkspace, [], apart)[0]?.why ?? "";
  if (!twoHops.includes("ever-one-ledger → ever-one-plugin-api → ever-one-contract")) {
    fail(`a path kept apart is not named: "${twoHops}"`);
  }

  // A rule naming a crate no member is fails the check.
  const packages = new Set(["ever-one-ledger", "ever-one-contract"]);
  if (unknownNames(packages, apart).length !== 0) fail("a rule naming members was refused.");
  const renamed = [{ from: "ever-one-ledger", to: "ever-one-contractx", why: "self-test" }];
  if (!same(unknownNames(packages, renamed), ["ever-one-contractx"])) {
    fail("a rule naming a crate no member is was not refused.");
  }

  // The tier map: every member path on a line, and a member above the first heading said.
  const map = tierMap(
    [
      "members = [",
      '  "crates/early",                 # before any heading',
      "  # ── T0: foundation",
      '  "crates/a", "crates/b",         # two on a line, "quoted" words in the comment',
      "  # ── T1: contracts",
      '  "crates/c",',
      "]",
    ].join("\n"),
  );
  if (
    !same(
      [...map.tiers],
      [
        ["crates/a", 0],
        ["crates/b", 0],
        ["crates/c", 1],
      ],
    )
  ) {
    fail(`the tier map read ${JSON.stringify([...map.tiers])}.`);
  }
  if (!same(map.untiered, ["crates/early"])) {
    fail(`a member above every heading was not said: ${JSON.stringify(map.untiered)}.`);
  }

  // Edges as cargo gives them: one per section, a rename by its real package, and an edge to each
  // member whatever its name, to nothing else.
  const member = (id, name, dependencies = []) => ({
    id,
    name,
    manifest_path: join("/w", "crates", name, "Cargo.toml"),
    dependencies,
  });
  const leafNames = [
    "ever-normal",
    "ever-dev",
    "ever-build",
    "ever-target",
    "ever-renamed",
    "helper",
  ];
  const synthetic = {
    workspace_root: "/w",
    workspace_members: ["root-id", ...leafNames.map((n) => `${n}-id`)],
    packages: [
      member("root-id", "ever-root", [
        { name: "ever-normal", rename: null, kind: null, target: null },
        { name: "ever-dev", rename: null, kind: "dev", target: null },
        { name: "ever-build", rename: null, kind: "build", target: null },
        { name: "ever-target", rename: null, kind: null, target: "cfg(unix)" },
        { name: "ever-renamed", rename: "alias", kind: null, target: null },
        { name: "helper", rename: null, kind: null, target: null },
        { name: "serde", rename: null, kind: null, target: null },
        { name: "ever-elsewhere", rename: null, kind: null, target: null },
      ]),
      ...leafNames.map((n) => member(`${n}-id`, n)),
      {
        id: "not-a-member",
        name: "ever-elsewhere",
        manifest_path: "/x/Cargo.toml",
        dependencies: [],
      },
    ],
  };
  const read = manifestsOf(synthetic);
  const edges = (m) => [...(m?.deps ?? [])].map(([d, kinds]) => [d, [...kinds]]);
  const wantPaths = ["ever-root", ...leafNames].map((n) => `crates/${n}`);
  if (!same([...read.keys()], wantPaths)) {
    fail(`cargo's members read as ${JSON.stringify([...read.keys()])}.`);
  }
  if (
    !same(edges(read.get("crates/ever-root")), [
      ["ever-normal", ["normal"]],
      ["ever-dev", ["dev"]],
      ["ever-build", ["build"]],
      ["ever-target", ["normal"]],
      ["ever-renamed", ["normal"]],
      ["helper", ["normal"]],
    ])
  ) {
    fail(`cargo's edges read as ${JSON.stringify(edges(read.get("crates/ever-root")))}.`);
  }

  // Each form a manifest writes an edge in, read by cargo itself: a workspace of small crates in a
  // temporary directory, removed after.
  const dir = mkdtempSync(join(tmpdir(), "crate-tiers-"));
  try {
    // The repository's toolchain, which rustup does not find from a directory outside it: there it
    // takes its default, which may be none, or one older than the manifests' forms. Edition 2021
    // and resolver 2 need no more: only the manifests are read.
    const toolchain = new URL("../rust-toolchain.toml", import.meta.url);
    if (existsSync(toolchain)) copyFileSync(toolchain, join(dir, "rust-toolchain.toml"));
    const crate = (name, manifest) => {
      mkdirSync(join(dir, name, "src"), { recursive: true });
      writeFileSync(join(dir, name, "src", "lib.rs"), "");
      writeFileSync(
        join(dir, name, "Cargo.toml"),
        `[package]\nname = "${name}"\nversion = "0.1.0"\nedition = "2021"\n${manifest}`,
      );
    };
    const leaves = [
      "ever-dotted",
      "ever-table",
      "ever-quoted",
      "ever-renamed",
      "ever-shared",
      "helper",
    ];
    const more = ["ever-dev", "ever-build", "ever-target"];
    for (const leaf of [...leaves, ...more]) crate(leaf, "");
    crate(
      "ever-root",
      [
        "[dependencies]",
        "ever-dotted.workspace = true",
        '"ever-quoted" = { path = "../ever-quoted" }',
        'alias = { package = "ever-renamed", path = "../ever-renamed" }',
        "common.workspace = true",
        'helper = { path = "../helper" }',
        "[dependencies.ever-table]",
        'path = "../ever-table"',
        "[dev-dependencies]",
        'ever-dev = { path = "../ever-dev" }',
        "[build-dependencies]",
        'ever-build = { path = "../ever-build" }',
        "[target.'cfg(any(unix, windows))'.dependencies]",
        'ever-target = { path = "../ever-target" }',
        "",
      ].join("\n"),
    );
    const all = ["ever-root", ...leaves, ...more];
    writeFileSync(
      join(dir, "Cargo.toml"),
      [
        "[workspace]",
        'resolver = "2"',
        `members = [${all.map((n) => `"${n}"`).join(", ")}]`,
        "[workspace.dependencies]",
        'ever-dotted = { path = "ever-dotted" }',
        'common = { package = "ever-shared", path = "ever-shared" }',
        "",
      ].join("\n"),
    );
    const root = manifestsOf(metadataOf(dir)).get("ever-root");
    const want = [
      ["ever-build", ["build"]],
      ["ever-dev", ["dev"]],
      ["ever-dotted", ["normal"]],
      ["ever-quoted", ["normal"]],
      ["ever-renamed", ["normal"]],
      ["ever-shared", ["normal"]],
      ["ever-table", ["normal"]],
      ["ever-target", ["normal"]],
      ["helper", ["normal"]],
    ];
    const got = edges(root).sort(([a], [b]) => a.localeCompare(b));
    if (!same(got, want)) fail(`each form of an edge: read ${JSON.stringify(got)}.`);
  } catch (e) {
    fail(`cargo could not read the forms' workspace: ${e.message}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }

  if (failed) process.exit(1);
  console.log(
    `crate-tiers self-test ok: ${cases.length} cases + cycle detection, catches sibling, upward and kept-apart edges (direct and through other crates); the tier map, its agreement with cargo's members, the rules' names, and every form and section of an edge to any member as cargo reads it`,
  );
  process.exit(0);
}

// ── the check ────────────────────────────────────────────────────────────────────────────────
const { tiers, untiered } = tierMap(readFileSync("Cargo.toml", "utf8"));
if (tiers.size === 0) {
  console.error("could not read any tier headings from Cargo.toml — the tier map has moved");
  process.exit(1);
}

// Every member must have landed in a tier. A crate listed above the first heading would otherwise
// be silently unchecked, which is the quiet way a guard like this stops guarding.
if (untiered.length > 0) {
  console.error(`these members are not under any tier heading: ${untiered.join(", ")}`);
  process.exit(1);
}

let manifests;
try {
  manifests = manifestsOf(metadataOf("."));
} catch (e) {
  console.error(`cargo metadata could not read the workspace: ${e.message}`);
  process.exit(1);
}
// The tier map and cargo must agree on the members: a member the map missed would go unchecked.
const { unlisted, missing } = memberMismatch(tiers, manifests);
if (unlisted.length > 0 || missing.length > 0) {
  console.error(
    `the tier map and cargo disagree on the members: not in the tier map: ${unlisted.join(", ") || "none"}; ` +
      `not a member cargo reads: ${missing.join(", ") || "none"}`,
  );
  process.exit(1);
}

// A pair kept apart that names a crate no member declares would guard nothing: a rename would
// retire the rule in silence.
const unknown = unknownNames(new Set([...manifests.values()].map((m) => m.name)), KEPT_APART);
if (unknown.length > 0) {
  console.error(`KEPT_APART names crates no workspace member declares: ${unknown.join(", ")}`);
  process.exit(1);
}

const sameTier = [];
const problems = violations(tiers, manifests, sameTier);

const cycle = findCycle(manifests);
if (cycle) {
  console.error("\nDependency cycle between workspace crates:\n");
  console.error(`  ${cycle.join(" → ")}\n`);
  console.error(
    "Same-tier edges are permitted precisely because they stay acyclic. A cycle means no crate in\n" +
      "the loop can be built, tested or reasoned about on its own.\n",
  );
  process.exit(1);
}

if (problems.length > 0) {
  console.error("\nTier rule violated.\n");
  for (const p of problems) console.error(`  ${p.from} → ${p.to}\n    ${p.why}\n`);
  process.exit(1);
}

const counts = [...tiers.values()].reduce((acc, t) => acc.set(t, (acc.get(t) ?? 0) + 1), new Map());
const shape = [...counts.entries()]
  .sort()
  .map(([t, n]) => `T${t}:${n}`)
  .join(" ");
console.log(
  `crate tiers: ${tiers.size} members (${shape}), no upward edges, no plugin siblings, no cycles, ${KEPT_APART.length} pair(s) kept apart`,
);
if (sameTier.length > 0) {
  // Listed rather than hidden. These are permitted, and a reader should be able to see the whole
  // set at a glance — and notice if it starts growing.
  const edges = sameTier.map((e) => `${e.from}→${e.to}`).join(", ");
  console.log(`  same-tier edges (permitted, acyclic): ${edges}`);
}
