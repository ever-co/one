# Plan H21: Zero on compute

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data (expand-only; nothing renamed or dropped)

```sql
-- hosting
ALTER TABLE p_hosting.renders
  ADD COLUMN IF NOT EXISTS tier TEXT NOT NULL DEFAULT 'native'
    CHECK (tier IN ('native','opengap','flue','eve')),
  ADD COLUMN IF NOT EXISTS build_result JSONB;          -- the allow-listed fields of `0 build --json` (layout, node, eve)
ALTER TABLE p_hosting.sites
  ADD COLUMN IF NOT EXISTS resource_id TEXT,            -- the zero-site resource (H01)
  ADD COLUMN IF NOT EXISTS release_id TEXT;             -- the release this row serves (zero-runtime) or delivered
CREATE TABLE IF NOT EXISTS p_hosting.deliveries (      -- sites served by a workload target (not zero-runtime:ever)
  project_id TEXT NOT NULL, env TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '',
  workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, target_id TEXT NOT NULL,
  render_id TEXT NOT NULL REFERENCES p_hosting.renders(render_id), release_id TEXT NOT NULL,
  revalidate_token TEXT NOT NULL, ui_token TEXT NOT NULL, logs_token TEXT,   -- sealed, same AAD scheme as sites
  last_deployed_at TIMESTAMPTZ NOT NULL DEFAULT now(), removing_at TIMESTAMPTZ,
  PRIMARY KEY (project_id, env, ref_key)
);
-- hosting-local
ALTER TABLE p_hosting_local.renders
  ADD COLUMN IF NOT EXISTS tier TEXT NOT NULL DEFAULT 'native', ADD COLUMN IF NOT EXISTS build_result JSONB;
ALTER TABLE p_hosting_local.sites ADD COLUMN IF NOT EXISTS resource_id TEXT;
```

`p_hosting.sites` keeps serving `zero-runtime:ever` unchanged; `deliveries` holds the tokens and pointers of sites on
other targets, so the zero-runtime code paths read no new rows. After a move completes a (project, env, ref) is in
exactly one of the two tables; during it the new row is written before the old one goes (create-before-destroy).
`p_hosting.hosts` is shared by both. The `sealed_columns` list gains the three `deliveries` token columns (AAD
`hosting:{project}:{env}{ref}:{which}`).

## 2. Contracts

- `deploy::zero`: `ZeroSiteSpec` (spec decision 3), `Tier`, `BuildResult` (allow-listed fields; unknown keys ignored),
  `compile(&ZeroSiteSpec, &ZeroRelease { render_id, store, tier, build_result }, &EnvCtx) -> Result<Workload,
  Problems>` (spec decision 6 table; pure), `pub static KIND: KindRegistration`.
- `resources`: `ResourceKinds::register` accepts a pointer-equal static twice; a different registration for an id is
  a boot error (test both).
- `deploy`: `RuntimeCall`, `RuntimeResponse`, `Runtimes::call` (dispatch: a `RuntimeDirectory` that answers a direct
  `base_url`, else the placement's adapter `http_call`); `WorkloadTarget::http_call(cx, target, subject, process,
  port, HttpRequest) -> Result<HttpResponse, TargetError>` with a default body returning `Unsupported`.
- `node-proto`: `Command::HttpCall { process_key, port, method, path, headers, body }` (≤ 1 MiB each way, 30 s; the
  agent connects only to the process's own container address).
- Secret references of provider `zero-site` (`render-url/<render>`, `token/<project>/<env>/<ref>/<which>`): `hosting`
  registers the resolver H09 dispatches to; the render URL is minted at resolve time (HMAC, `ONE_HOSTING_URL_KEY`,
  24 h expiry for workload targets; zero-runtime keeps its URL).

## 3. Programs (H02)

| Program | Group / conflict | Steps |
|---|---|---|
| `hosting.deploy` | `resource-lifecycle` per (project, env, ref) / Supersede | `build` (start the runner task; same payload) → `wait_build` (task events; cancel ends the task) → `record_render` (artefact key, tier, `build_result`; a failed or canceled task ends `error`/`canceled`) → `release` (compile via `deploy::zero`, H01 release) → `deliver` (zero-runtime: `repoint`; else child `deployments.rollout` and the `deliveries` row) → `report` |
| `hosting.backfill_resources` | singleton | for each `sites` row with `ref_key = ''`: create the `zero-site` resource placed on `zero-runtime:<store>` (by name, idempotent) → write `resource_id` |
| `hosting.reap_previews` | schedule (existing hourly job) | unchanged for `sites`; refs on workload targets are H12 instances that H12's lifetime removes; `hosting` drops their `deliveries` row on H12's removal event and keeps the host |
| `hosting.remove_deleted` | existing sweep | + `deliveries` rows: destroy through the target first, then the row (same order rule as `removed.rs`) |

The `TASK_FINISHED` consumer stays registered for one release as a forwarder to `hosting.deploy` (deployments started
before the upgrade finish on the old path), then becomes a no-op; its tests keep running against the program.

## 4. `zero-runtime` adapters

`hosting::ZeroRuntimeEver` implements `WorkloadTarget` for target kind `zero-runtime` with `config.store = hosting`:
`plan` compares the release's `render_id` with `sites.render_id`; `apply` calls the existing `repoint` path (same SQL,
same `apply_site`); `observe` reads the Deployment's `readyReplicas` through `k8s-apply` (H07 phase 1); `destroy` calls
`previews::remove_objects`; `logs` queries the `logs` plugin's store by project/env; `http_call` posts to the in-cluster
Service. `hosting-local::ZeroRuntimeLocal` mirrors it over the local proxy and process table. Capabilities are static
(spec decision 10). Both run the conformance scenarios in their crate's tests (stand-in API server; local processes).

## 5. `ever-one site` (runner-agent)

After unpack: for each name in `EVER_SITE_STATE_DIRS` (validated: one path segment, no `..`), move a render-shipped
directory's content into `<root>/<name>` only when the target is empty, then replace it with a symlink. Role `eve`:
`EVER_SITE_COMMAND` from the release (the build result's Eve command), `PORT` = the Eve port; SIGTERM → write the drain
marker the Eve supervisor understands (or, if none, stop accepting by closing the listener) → wait ≤
`EVER_SITE_GRACE_SECONDS` → SIGKILL the child. Existing tests run with the new variables unset.

## 6. Frontend

Zero project page "Hosting" card per environment: target (with kind icon), tier and its source ("from the build of
<commit>"), replicas, resources, state volume (link to H13's page), the host, a "Move to…" dialog (target picker with
the capability check and the plan preview), and the active `hosting.deploy` program timeline (H02). Live on topics
`resources`, `deployments`, `programs`.

## 7. Tests

Unit: `compile` per tier (goldens), `BuildResult` parsing (unknown keys ignored), state-dir symlinks (temp dirs),
`http_call` path filter. Integration (real Postgres): backfill idempotence; `hosting.deploy` crash at every step and the
race tests of spec 003 decision 18; meter emission by target; offers. Sandboxes: native site on `node-sandbox` and
`kube-sandbox`; move between them; Flue/Eve fixture renders (a tiny Node program that writes a state marker; an Eve
stand-in that answers `/eve/v1` and holds a session file). The whole existing hosting e2e suite is the guard of A-H21-1.

## 8. Phases

1. Contracts (`deploy::zero`, `Runtimes::call`, `http_call`, registry rule), tier columns, backfill (A-H21-1, 13).
2. `zero-runtime:ever` and `:local` adapters + conformance (A-H21-2); offers (A-H21-11).
3. `hosting.deploy` program, delivery to workload targets, `deliveries` table, secret references (A-H21-3, 8, 9, 10).
4. Tiers on targets: Flue and Eve, `ever-one site` changes (A-H21-5, 6).
5. Runtime calls through targets; `renderer-zero` and console switched (A-H21-7).
6. Moves and previews on targets (A-H21-4, 12); surfaces and console card (A-H21-14); docs (`docs/platform/hosting.md`).
