# Plan H42: framework output contract

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_frameworks (names, digests and counts; no file content)
CREATE TABLE p_frameworks.outputs (                      -- out_…; one per build that produced an output
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', build_id TEXT, origin TEXT NOT NULL CHECK (origin IN ('build','prebuilt','render')),
  contract INT NOT NULL, end_state TEXT NOT NULL CHECK (end_state IN ('build-output','server','static')),
  framework JSONB NOT NULL, adapter JSONB, preset_id TEXT, preset_version TEXT,
  config JSONB NOT NULL,                                 -- normalised config.json (≤ 1 MiB): routes, redirects, headers, static, images, schedules, skew, cache, bindings
  asset_set TEXT, functions JSONB NOT NULL DEFAULT '[]', -- [{ name, artifact digest, handlers, limits, triggers }]
  server JSONB,                                          -- { image digest, command, port, health, state_dirs, siblings }
  prerender JSONB,                                       -- { index_digest, count }
  blob_stages JSONB NOT NULL DEFAULT '[]',               -- [{ store, stage prefix, objects, bytes }]
  env JSONB NOT NULL DEFAULT '{}',                       -- { inlined: [names], required: [names] }
  compat JSONB, host JSONB,                              -- { date, flags }; { os, arch } for prebuilt outputs
  findings JSONB NOT NULL DEFAULT '[]', placeholder_heads BOOLEAN NOT NULL DEFAULT false,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX outputs_resource ON p_frameworks.outputs (resource_id, created_at DESC, id DESC);
CREATE UNIQUE INDEX outputs_build ON p_frameworks.outputs (build_id) WHERE build_id IS NOT NULL;
CREATE TABLE p_frameworks.release_outputs (release_id TEXT PRIMARY KEY, output_id TEXT NOT NULL, resource_id TEXT NOT NULL);
CREATE TABLE p_frameworks.presets (                      -- fwp_…; installation overrides and additions (workspace_id NULL = installation)
  id TEXT PRIMARY KEY, workspace_id TEXT, preset_id TEXT NOT NULL, document JSONB NOT NULL, enabled BOOLEAN NOT NULL DEFAULT true,
  updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX presets_scope ON p_frameworks.presets (coalesce(workspace_id, ''), preset_id);
CREATE TABLE p_frameworks.notices (                      -- one row per (resource, kind) while a condition holds
  resource_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('compat_date_old','compat_ending','contract_ending','placeholder_heads')),
  detail JSONB, since TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, kind)
);
```

An output row is kept while its build is kept (H11: 365 days) or a kept release names it. `out_` and `fwp_` are
registered in `ObjectResolvers`. Quota keys declared at `init`: `frameworks.prerender_entries` (100,000 / 1,000,000 /
10,000,000), `frameworks.routes` (2,048, a ceiling of the contract).

## 2. Contracts

```rust
// crates/contracts/frameworks (T1)
pub struct BuildOutput { pub config: Config, pub build: BuildInfo, pub functions: Vec<FunctionEntry>,
    pub server: Option<ServerEntry>, pub prerender: Option<PrerenderIndexRef>, pub blobs: Vec<BlobDir>, pub static_dir: Option<PathBuf> }
pub struct OutputRecord { /* the columns of p_frameworks.outputs */ }
pub fn compile(record: &OutputRecord, spec: &SiteSpec, caps: &Capabilities) -> Result<WorkloadParts, CompileError>;
pub trait BuildOutputs { fn record(&self, draft: OutputDraft) -> Result<OutputId>; fn for_build(&self, build: &str) -> Option<OutputRecord>;
    fn for_release(&self, release: &str) -> Option<OutputRecord>; fn units(&self, record: &OutputRecord) -> Vec<FunctionUnitSpec>; }  // read by H43
pub trait Presets { fn all(&self, workspace: Option<&str>) -> Vec<Preset>; fn detect(&self, tree: &dyn FileTree) -> Detection; }
pub mod compat { pub struct Flag { pub name: &'static str, pub enable_date: Date, pub description: &'static str }
    pub fn register(flags: &'static [Flag]); pub fn enabled(flag: &str, date: Date, flags: &[String]) -> bool;
    pub fn between(from: Date, to: Date) -> Vec<&'static Flag>; pub const LATEST: Date; }
```

- **Schemas** (`crates/contracts/frameworks/schema/output/v1/`): `config.json`, `build.json`, `function.json`,
  `server.json`, `prerender-entry.json`, generated from the Rust types (`schemars`) and checked in; a test fails when
  types and files differ. `Config` uses `#[serde(flatten)] extensions: BTreeMap<String, Value>` restricted to `x-` keys.
- **`WorkloadParts`**: `assets: Option<AssetsRef>`, `functions: Vec<FunctionUnit>`, `processes: Vec<Process>`, `routes:
  Vec<Route>`, `dispatch: Vec<DispatchRule>`, `prerenders`, `images`, `skew`, `jobs: Vec<Job>`, `compat`, `conditions`.
- **`deploy::workload`** (additive, omitted when empty): `Workload.dispatch: Vec<DispatchRule { path, methods, has,
  missing, to: Function(String) | Process { name, port } | Static(String) | Status(u16), headers, cache:
  Option<RouteCache> }>`; `Workload.compat: Option<Compat { date, flags }>`. `Workload::problems`: a route needs
  `process`, `function` or `Workload.assets`; every `dispatch.to` names an existing unit or process; ≤ 2,048 rules.
- **`formats::build_output`** (T2): `read(dir) -> Result<(BuildOutput, Vec<Finding>), Vec<OutputError>>` (streaming for
  `index.ndjson`), `cross_check(&BuildOutput)`, `placeholder_heads(&BuildOutput)`; uses H37's `Finding` and key-path
  accounting, so every key is either mapped, an extension or a warning.
- **`build-detect`**: `Preset` documents under `presets/` (embedded with `include_dir`), `FileTree` (exists in H11's
  design: disk, checkout, H08 tree), `detect(tree, presets) -> Detection { chosen, offered[], evidence[] }`,
  `BuildPlan` gains `preset`, `end_state`, `output_dir`, `adapter`, `lift_assets`, `generated_env`.
- **Kind `site`** (`KindRegistration`): schema `{ source, build { framework, root_dir, install, build, output_dir,
  output, node_version, env }, serve, cache, skew, images, schedules, resources, autoscale, bindings[],
  compatibility_date, compatibility_flags[] }`; `compile` = load the release's output record → `frameworks::compile`;
  `outputs`: `url`, `internal_url`; `edges` from bindings; `data_bearing: false`.
- **Fakes:** `DevRuntime` fake (in-process handler map); fixture outputs under `crates/formats/fixtures/output/{valid,
  invalid,kit}`; `builder-fake` returns a fixture directory for strategy `framework`.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `builds.run` (H11; steps added for strategy `framework`) | program per build | `plan` (preset, commands, reserved variables, adapter injection) → `build` (two BuildKit runs, §4) → `artefacts` (validate in the client container; asset upload; function bundles; server image; blob stages; all under the build's grant) → `record` (`BuildOutputs::record`; the build row gets `output_id`) |
| `frameworks.on_release` | consumer of release events | write `release_outputs`; ask H44 to fill each store's generation from its stage; emit `output.recorded` |
| `frameworks.prebuilt` | action + program per upload | verify the draft against the uploaded artefacts (digests exist, grants match) → `record` → `DeployRequests::request` with the output |
| `frameworks.notices` | schedule daily | recompute `notices` (dates older than 3 years, gates and contract versions in their last months, placeholder heads); H17 events on a new row |
| `frameworks.prune` | schedule daily | delete output rows whose build and releases are gone; delete their blob stages |

## 4. Builder, runtime and adapters

- **Build runs.** The builder writes two Dockerfiles from the plan (kept on the build, H11 decision 8). Run 1: base
  image by digest → cache mounts for the package manager and the preset's `cache_dirs[]` → `install` → `build` with
  variables as BuildKit secrets or arguments (H11 decision 15) and `/opt/ever/adapters` mounted read-only; its export
  stage copies `<output_dir>` (and `static.dir` or `lift_assets[]` for end states (a) and (c)) to a local directory of
  the client container (`--output type=local`). The client container runs `ever-one output validate`, then the
  artefact step. Run 2 (only with a server entry): `FROM <server.base_image>` + the exported `server/` → an image
  pushed and signed like any build. Function entries are pushed as H43 bundles after H43's check mode.
- **Adapter injection** (preset `inject`): `{ env: { NITRO_PRESET: "/opt/ever/adapters/nitro" } }`, `{ env: {
  NEXT_ADAPTER_PATH: "/opt/ever/adapters/next/index.js" } }`; skipped when the repository's manifest lists the adapter
  package. Adapter versions are pinned in the builder image and recorded in `build.json`; both variable names are
  confirmed against the pinned framework versions of the fixtures at build time.
- **Dispatch at the edge.** `CacheState.resources[].current.dispatch` (H39) carries the compiled table; the cache
  service evaluates it with the shared `rules` matcher and calls the origin listener with the chosen route key. The
  fallback process (`ever-one static --front`) links the same matcher and proxies to the unit's listener or the
  process port on the environment network.
- **Zero.** `hosting.deploy` `record_render`: after the render is stored, `formats::build_output::read` on the unpacked
  tree; found → an output row with `origin: render` and the render's files uploaded as an asset set; `zero-site`
  compile merges `frameworks::compile` parts with H21's tier mapping (H21's processes win where both name one).
- **Adapters** (TypeScript, built and tested in the One repository's JS workspace; no dependency on One's packages
  at run time except `@ever-one/bindings` for the cache driver and handlers): `nitro` (a preset definition, an entry
  module, the storage driver, `routeRules` and task mapping), `next` (`modifyConfig`, `onBuildComplete`, the cache
  handler classes, the image alias, key generation hint), `vite` (the environment plugin, `DevRuntime` client).
  `packages/sdk/one-output`: types generated from the schemas and `writeOutput(dir, output)` with validation.

## 5. Frontend (`packages/plugins/frameworks`)

`ImportDetect` (framework, commands, end state, editable; reads `frameworks.detect` on H08's tree), the `site` entry in
H25's new-resource flow, `releaseTabs` entry `build-output` (`RouteTable`, `FunctionList`, `ServerEntry`,
`PrerenderTable` with paging, `ScheduleList`, `ImagePolicy`, `Findings`), `CompatCard` with `CompatDiff`, the
`PlaceholderHeads` banner. Live on `frameworks:<workspace>`.

## 6. Tests

- **Unit:** schema round trips; reader errors with JSON pointers; cross-checks; `compile` determinism and precedence;
  dispatch matching (shared vectors with H39's rule tests); detector predicates, `supersedes` and `weak`; `compat`
  (`proptest` over dates and flags); reserved-variable injection; the inlined-variable promote rule.
- **Fixtures:** 30 valid and 60 invalid outputs; a fixture repository per preset (detection on disk and through the
  H08 fake tree); golden Dockerfiles for both build runs.
- **Integration (real Postgres;** `builder-fake`, `edge-fake`, H43's fake driver, H44 fakes): output → release with
  every part; failed artefact step; prebuilt flow; Zero render with and without the directory; notices; prune.
- **Adapters:** each package builds its fixture app in CI (the framework versions are pinned dev dependencies of
  the fixtures only) and the written directory passes `validate`; the Next.js cache handlers run against the fake
  gateway; the Nitro storage driver against H44's fake; licence gate over the three dependency trees.
- **Conformance:** the kit K1–K14 on `node-sandbox` for the fixtures; a breaking fixture per scenario.
- **End to end:** repository → detect → build → release → request for scenarios 1–5 on `node-sandbox`; scenario 1 on
  `kube-sandbox`; console import and Build output tab (axe and keyboard).

## 7. Phases

1. Types, schemas, the reader, fixtures, `ever-one output validate|inspect` (A-H42-2, 3).
2. Plugin, kind `site`, `compile`, `Workload.dispatch` and `compat` fields, output records (A-H42-1, 4, 6).
3. Presets and detection; the import screen (A-H42-7, 20).
4. Strategy `framework`: build runs, artefact step, end states (a) and (c), lifted assets, reserved variables
   (A-H42-10, 13, 14).
5. Dispatch at the edge and in the fallback; prebuilt deploys (A-H42-5, 15).
6. Compatibility dates (A-H42-16).
7. The Nitro preset (A-H42-8). 8. The Next.js adapter (A-H42-9).
9. Zero intake and the transition (A-H42-11, 12).
10. The kit runner, the development plugin, surfaces, console, docs `docs/platform/frameworks.md`,
    `docs/reference/build-output-v1.md`, `docs/platform/compatibility-dates.md` (A-H42-17–20).
