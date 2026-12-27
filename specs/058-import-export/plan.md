# Plan H37: import and export

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model (`p_imports`, migrations owned by the `imports` plugin)

```sql
CREATE TABLE p_imports.imports (
  id TEXT PRIMARY KEY,                      -- imp_<ulid>
  workspace_id TEXT NOT NULL, project_id TEXT, environment_id TEXT,
  source JSONB NOT NULL,                    -- {kind: upload|paste|git|cluster|host|tree|bundle, ...address only}
  formats TEXT[] NOT NULL DEFAULT '{}',
  files JSONB NOT NULL DEFAULT '[]',        -- [{path, sha256, bytes, format}] — digests, never content
  status TEXT NOT NULL CHECK (status IN ('draft','planned','applying','applied','failed','discarded')),
  report JSONB NOT NULL DEFAULT '[]',       -- findings
  mapping JSONB NOT NULL DEFAULT '{}',      -- person's overrides (JSON Pointer → value)
  plan JSONB, result JSONB,                 -- created/updated ids, old→new id map for bundles
  program_id TEXT, created_by TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  expires_at TIMESTAMPTZ NOT NULL           -- sealed sources deleted at apply/discard or here (7 days)
);
CREATE INDEX imports_workspace ON p_imports.imports (workspace_id, created_at DESC);

CREATE TABLE p_imports.data_jobs (
  id TEXT PRIMARY KEY,                      -- dmj_<ulid>
  import_id TEXT NOT NULL REFERENCES p_imports.imports(id),
  kind TEXT NOT NULL CHECK (kind IN ('database','volume')),
  origin JSONB NOT NULL,                    -- {upload|url_secret_ref|host_container|host_path}
  target_resource_id TEXT NOT NULL, status TEXT NOT NULL, bytes BIGINT, sha256 TEXT,
  confirmed_by TEXT, program_id TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);

CREATE TABLE p_imports.exports (
  id TEXT PRIMARY KEY,                      -- xpt_<ulid> (exp_ is the provisioner's)
  workspace_id TEXT NOT NULL, scope TEXT NOT NULL CHECK (scope IN ('project','workspace','server')),
  project_ids TEXT[] NOT NULL DEFAULT '{}', environments TEXT[] NOT NULL DEFAULT '{}',
  formats TEXT[] NOT NULL, includes JSONB NOT NULL,      -- {secrets, data, images, members}
  recipient_fingerprint TEXT,               -- bundles only (spec 019 fingerprint)
  status TEXT NOT NULL CHECK (status IN ('building','ready','failed','expired')),
  storage_key TEXT, bytes BIGINT, sha256 TEXT, program_id TEXT,
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL
);
```

`p_compute.servers` gains `transferred_to TEXT, transferred_at TIMESTAMPTZ` (expand-only; archived rows keep their
history).

## 2. `crates/formats` (T2)

- Readers return `Read<T> { doc: ManifestV2Fragment, findings: Vec<Finding>, accounted: KeyPaths }`; `KeyPaths` records
  every path read; `assert_accounted(input_paths, mapped ∪ reported)` is the property every reader test runs.
- `compose`: Compose Specification model (`serde_norway`), merge, `include`, `extends`, profiles, interpolation, mapping
  per H05 decision 17 + spec decision 8. `apps` keeps `pub use ever_one_formats::compose` (its tests unchanged).
- `procfile`, `app_descriptor`, `blueprint`, `kubernetes` (typed subset of core kinds plus CloudNativePG `Cluster`;
  unknown kinds kept as raw for findings), `helm_release` (base64 → `flate2` gunzip → JSON → chart files + values),
  `labels` (two routing grammars), `host_inventory` (engine JSON → stacks), `profiles` (JSON Pointer mapping engine).
  Compose interpolation reads `.env` files with `dotenvy` (H09's grammar); `.env` imports themselves go to H09's
  `variables.import`, templated Compose to H22's `catalog.convert`.
- Writers: `compose` (workload → Compose), `readme`. Kubernetes files come from H07's `export` (flat layout), `.env`
  files from H09's `variables.export`, both invoked as actions.

## 3. Programs (H02)

| Program | Group | Steps |
|---|---|---|
| `imports.apply` | `import:<project>` (Queue) | `revalidate` (sources unchanged by digest) → `plan` (dry run through each sub-action) → `create_environment?` → `resources` → `variables` → `volumes` → `databases` → `jobs` → `domains` → `data_jobs` (children) → `deploy?` (H10, optional) → `cleanup` (delete sealed sources) |
| `imports.data_job` | `data:<resource>` (Refuse) | `prepare` (target ready, destination object) → `transfer` (bounded stream into the destination object, checksum) → `restore` (H15 `backups.import` external mode, or H13 for volumes) → `verify` (row counts / file hashes) |
| `imports.adopt` | `adopt:<server>` (Refuse) | `adopt_volumes` (H13 `volumes.adopt`) → per stack: `stop_old` → `start_new` → `wait_healthy` → `confirm`; on fail `restore_old` |
| `exports.build` | `export:<workspace>` (Queue) | `collect` (manifests, artefacts) → `dumps` (children: H15 logical dumps, H13 archives) → `images?` → `pack` (spec 019) → `store` → `ready` |
| `compute.transfer_server` | `resource-lifecycle` of the server (Refuse) | `export_config` → `wait_import` (B acknowledges with the enrolment token) → `reenroll` (agent command) → `wait_offline_here` → `archive` |

## 4. Agent (`node-proto` additions)

`agent.reenroll { url, enrolment_token, ca_bundle }` (keeps the old link until the new one is up, then drops it);
`aliases.set { map }` consulted by `observe` and replaced by the next rollout; `adopt.stop { container_ids, plan_id }`
and `adopt.restore { container_ids, plan_id }` refused unless the plan id was signed into the session by One with the
person's confirmation (H04 decision 14's session rule).

## 5. Frontend (`packages/plugins/imports`)

Import wizard: source picker (drop zone, paste, repository path, cluster release, host, bundle) → detected formats →
report grouped by severity with the mapping table (JSON Pointer → value, editable) and the source in the console's code
editor → plan preview (H03 plan dialog) → apply with optional first deploy, live program timeline. Migration assistant:
scan results as stacks with containers, volumes, routes; data-job checklist; adopt per stack; cut-over checklist with
live checks. Export pages in project and workspace settings (formats, includes, recipient, history, download).

## 6. Tests

- Corpus fixtures under `crates/formats/fixtures/` (100 Compose, 30 Kubernetes, 20 app descriptors, 20 blueprints,
  label-routing apps, host inventories) with expected manifests and findings (goldens).
- Integration on real Postgres: dry-run snapshot, permission refusals, planted secrets, idempotent re-import.
- `node-sandbox`: Compose import → deploy; Kubernetes set → node target; exported Compose run without One; adopt in place
  on a seeded legacy host; server transfer under load.
- `kube-sandbox`: Helm release adopt (pod UIDs; needs H07's render `adopt` flag) and copy (chart pushed to the H11
  registry as OCI).
- Two e2e installations in one test process (separate databases) for bundle round trips.

## 7. Phases

1. `crates/formats` with Compose (moved from `apps`), `.env`, Procfile; accounting property (A-H37-1, A-H37-2 partial).
2. `imports` plugin: sources, report, mapping, plan, `imports.apply` (A-H37-3…6).
3. Kubernetes, app descriptor and blueprint readers; templated Compose through `catalog.convert`; Helm copy/adopt
   (A-H37-2, 7, 8).
4. Exports: artefacts and bundles; bundle import; lapse paths (A-H37-9, 10, 11, 16).
5. Server transfer (A-H37-15).
6. Migration assistant: host scan, label grammars, profiles, data jobs, adopt in place (A-H37-12, 13, 14).
7. Limits, console pages, docs (A-H37-17).
