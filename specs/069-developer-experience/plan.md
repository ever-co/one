# Plan H48: developer experience

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_devlink
CREATE TABLE p_devlink.sessions (                       -- dvs_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT, account_id TEXT NOT NULL, device TEXT, access TEXT NOT NULL CHECK (access IN ('read','read-write')),
  bindings JSONB NOT NULL DEFAULT '[]',                 -- [{ name, kind, target_id }]
  token_id TEXT NOT NULL, forward_session TEXT, share_logs BOOLEAN NOT NULL DEFAULT false,
  status TEXT NOT NULL CHECK (status IN ('open','closing','closed','expired')),
  usage JSONB NOT NULL DEFAULT '{}', opened_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL,
  closed_at TIMESTAMPTZ
);                                                      -- index (environment_id) WHERE status = 'open'; (account_id, status)
CREATE TABLE p_devlink.tunnels (                        -- dvt_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, resource_name TEXT NOT NULL,
  account_id TEXT NOT NULL, host TEXT NOT NULL, relay TEXT, policy_id TEXT,          -- H41 ppl_…
  public_paths TEXT[] NOT NULL DEFAULT '{}', public BOOLEAN NOT NULL DEFAULT false,
  status TEXT NOT NULL CHECK (status IN ('reserved','open','idle','closed')), bytes_today BIGINT NOT NULL DEFAULT 0,
  last_seen_at TIMESTAMPTZ, opened_at TIMESTAMPTZ, reserved_until TIMESTAMPTZ NOT NULL
);
CREATE UNIQUE INDEX tunnels_host ON p_devlink.tunnels (host);
CREATE UNIQUE INDEX tunnels_owner ON p_devlink.tunnels (project_id, resource_name, account_id);

-- p_configsync
CREATE TABLE p_configsync.bindings (                    -- cfb_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, connection_id TEXT NOT NULL,
  repository TEXT NOT NULL, branch TEXT NOT NULL, path TEXT NOT NULL DEFAULT '', environments JSONB NOT NULL DEFAULT '{}',
  mode TEXT NOT NULL DEFAULT 'two-way' CHECK (mode IN ('export','two-way','file-first')),
  on_pull_request TEXT NOT NULL DEFAULT 'plan', on_merge TEXT NOT NULL DEFAULT 'plan',
  head_sha TEXT, file_hash TEXT, drift TEXT NOT NULL DEFAULT 'unknown' CHECK (drift IN ('unknown','in_sync','ahead','drifted')),
  drift_diff JSONB, checked_at TIMESTAMPTZ, writeback_pr JSONB, created_by TEXT, deleted_at TIMESTAMPTZ
);                                                      -- unique (project_id, repository, branch, path) WHERE deleted_at IS NULL
CREATE TABLE p_configsync.syncs (                       -- isy_…
  id TEXT PRIMARY KEY, scope TEXT NOT NULL CHECK (scope IN ('installation','workspace')), workspace_id TEXT,
  connection_id TEXT NOT NULL, repository TEXT NOT NULL, branch TEXT NOT NULL, path TEXT NOT NULL DEFAULT '',
  selector JSONB NOT NULL DEFAULT '{}', mode TEXT NOT NULL DEFAULT 'confirm' CHECK (mode IN ('confirm','auto')),
  prune BOOLEAN NOT NULL DEFAULT false, head_sha TEXT, applied_sha TEXT, pending_change_set TEXT,
  status TEXT NOT NULL DEFAULT 'idle', last_error TEXT, checked_at TIMESTAMPTZ, deleted_at TIMESTAMPTZ
);
CREATE TABLE p_configsync.objects (                     -- what a sync or binding owns (beside the ever.managed-by label)
  owner TEXT NOT NULL, object_id TEXT NOT NULL, kind TEXT NOT NULL, doc_path TEXT NOT NULL, doc_hash TEXT NOT NULL,
  PRIMARY KEY (owner, object_id)
);

-- p_claims
CREATE TABLE p_claims.claims (                          -- clm_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL UNIQUE, claim_token_hash BYTEA NOT NULL, deploy_token_id TEXT NOT NULL,
  source_address INET NOT NULL, source_prefix CIDR NOT NULL, status TEXT NOT NULL CHECK (status IN ('live','claimed','expired','revoked')),
  usage JSONB NOT NULL DEFAULT '{}', created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL,
  claimed_by TEXT, claimed_at TIMESTAMPTZ
);                                                      -- index (source_prefix, created_at); (expires_at) WHERE status = 'live'
CREATE UNLOGGED TABLE p_claims.challenges (nonce BYTEA PRIMARY KEY, difficulty INT NOT NULL, expires_at TIMESTAMPTZ NOT NULL, used BOOLEAN NOT NULL DEFAULT false);

-- p_diag
CREATE TABLE p_diag.bundles (                           -- sbn_…
  id TEXT PRIMARY KEY, workspace_id TEXT, scope JSONB NOT NULL, status TEXT NOT NULL, program_id TEXT, storage_key TEXT,
  size_bytes BIGINT, redactions INT, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL
);

-- expand migrations in other plugins' sets, owned by this spec
ALTER TABLE p_changesets.change_sets ADD COLUMN IF NOT EXISTS undo_of TEXT, ADD COLUMN IF NOT EXISTS source JSONB,   -- { binding | sync, sha, file_hash }
  ADD COLUMN IF NOT EXISTS deploy TEXT NOT NULL DEFAULT 'affected';                -- origin and apply_mode gain values (text columns)
CREATE UNIQUE INDEX IF NOT EXISTS drafts_person ON p_changesets.change_sets ((author->>'account'), environment_id)
  WHERE status = 'draft' AND origin = 'person';
ALTER TABLE p_secrets.variables ADD COLUMN IF NOT EXISTS dev BOOLEAN NOT NULL DEFAULT true;
ALTER TABLE p_imports.imports ADD COLUMN IF NOT EXISTS checklist JSONB;            -- ckl_… items with state
ALTER TABLE one_workspaces ADD COLUMN IF NOT EXISTS temporary_until TIMESTAMPTZ;  -- core migration (tenancy)
```

`docs` has no table: the bundle is embedded (`include_dir`) or read from `ONE_DOCS_DIR`. The id prefixes are
registered in `ObjectResolvers`. Dev-session and tunnel tokens are signed, not stored (ids only, for revocation).

## 2. Contracts

- **`crates/contracts/configsync`** (T1): `ConfigSections` slot of `Section { key, scope: Project | Workspace |
  Installation, kind: Option<&str>, schema, read(cx, scope_id) → Value, plan(cx, scope_id, desired: &Value) →
  Vec<PlannedOp> }` (a `PlannedOp` is an action name and input, planned by `Action::plan`); `FileDoc { path, sha,
  text }`; `parse_project_file(text) → (ManifestV2, Spans)` (YAML `one:` block or JSON); `resolve(manifest,
  environment) → ManifestV2` (merge patch); a fake section. The core sections (resources, variables, domains) are
  registered by `resources`, `secrets`, `domains` through this slot like every other.
- **`crates/plugin-api`**: `fn staging(&self) → StagingKind { Config, Immediate }` (default: `Config` iff mutating
  and `plan` is structured); slot `Staging { decide(cx, action, headers) → Run | Stage { environment } }`; slot
  `DiagCollectors` of `Collector { name, scope, collect(cx, scope, since, sink) }`. `invoke` for a person:
  `authorize` → `Staging::decide` → `plan` → `ChangeSets::plan_op` → `202`.
- **`ChangeSets` slot (H52, grown):** `plan_set(cx, origin, source, ops[]) → chg` (a whole set in one call, for
  plans and syncs), `undo(chg) → chg`, `rebase(chg)`, `list_applied(scope, cursor)`; the fake follows.
- **Dev grants** (`crates/contracts/bindings`): `DevGrant { session, account, bindings[], access, expires_at }` in
  `GatewayState`; token claims `{ aud: "ever-bindings-dev", sid, exp }` signed with the environment key H44 already
  delivers; the data API answers `403 dev_read_only | dev_binding_denied`.
- **Engines:** `sqlite` implementations of `KvEngine`, `QueueEngine`, `WorkflowJournal`, `VectorEngine`,
  `DatapointEngine`, `CacheEngine` in `crates/binding-gateway/src/engines/sqlite/` (feature `dev`; WAL mode; one
  connection per store; schema version in `user_version`). Each exports `skips() → &[(&str, &str)]`.
- **`DevRuntime` wire** (documented in `crates/dev-runtime/RPC.md`, vectors shared with H42's plugin tests):
  `start { entries[], bindings[], compatibility_date, flags[], env_names[] } → { url, token }`, `reload { modules[]
  } → { generation }`, `dispose`. Errors are JSON-RPC errors with One's problem codes.
- **Tunnel:** `TunnelToken { tunnel, host, relay, exp }` (ES256, 24 h, renewed over the tunnel); frames follow the
  relay's stream protocol (H47 decision 31; H06's relay before that). `edge-fake` gains a relay loop for tests.
- **`crates/registry`:** `Node::splice_block(text, key, new: &Node) → String` and `comments_dropped`.
- **Formats:** readers `app_spec`, `machine_toml`, `service_config`, `site_config`, `site_build_toml`,
  `function_config` (new), `blueprint`, `procfile`, `app_descriptor`, `kubernetes` (grown); `profiles/*.json` gain
  `fetch[] { path, paging, ids_from }`. TOML through the `toml` crate (MIT/Apache-2.0).

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `devlink.session` | program per session (group `dev:<env>`, parallel) | `grant` (`bindings.apply` with `dev_grants[]`) → `wait` (close, expiry, revoked rights) → `revoke` → `closed` |
| `devlink.tunnel` | program per tunnel | `reserve` host (H06) → `protect` (H41 policy) → `publish` route to the relay → `wait` (idle, limits, close) → `unpublish`; the reservation outlives it |
| `configsync.plan` | program per binding and commit (`Supersede`) | `fetch` (H08) → `parse` → per bound environment `ChangeSets::plan_set` → `comment` (pull requests) or `apply` (merge with `on_merge: apply`) |
| `configsync.drift` | schedule 15 min; consumer of `resources`, `secrets` events of bound projects (debounced 30 s) | read head → plan without writing → store `drift`, emit on change |
| `configsync.writeback` | program per binding (`Queue`); consumer of `changeset.applied` | collect owned ops → `splice_block` → branch, commit, pull request (one open per binding) → record `writeback_pr` |
| `configsync.sync` | program per sync (`Supersede`); push webhook and 5-minute schedule | `fetch` folder → validate documents → `plan_set` (origin `sync`) → `confirm` wait or auto-apply of `open` ops → record `applied_sha`, `objects` |
| `claims.expire` | schedule 5 min | expired `live` claims → stop resources → tombstone the workspace → revoke the token |
| `diag.bundle` | program per bundle | collectors in parallel (≤ 60 s each; node parts by `support.collect`) → `redact` → pack (spec 019) → store → `diag.bundle_ready` |
| `changesets.apply` (H52, grown) | — | after the ops: `deploy_environment` for affected resources unless `deploy = none`; on `apply_mode = on_merge` it starts from `configsync.plan` |

## 4. CLI, runtime, agent and edge changes

- **`crates/dev-runtime`:** `Supervisor` (child processes with process groups on Unix and job objects on Windows;
  ordered start by `depends_on`; restart back-off), `RuntimeHost` (H43's driver `render`/`argv`, one generation
  directory per reload, the old generation drained for 2 s), `GatewayHost` (the gateway in-process on a Tokio task),
  `PortMap`, `Watcher`, `RemoteForward` (opens the forward or `net` session and maps a local port to the remote
  gateway), `TunnelClient`, `RpcServer`. The TUI prints one prefixed line per process; `--json` emits NDJSON events.
- **Runtime archives:** the image pipeline that builds `one-function-runtime` also publishes
  `one-function-runtime-<version>-<os>-<arch>.tar.zst` with a signature to the registry (H11 non-image artefact).
- **Node agent (H04, additive):** `inventory.scan` (the read-only command list of H37 decision 23, run locally),
  `support.collect { parts[], since }` (agent log, engine info, edge and gateway status; size-capped at 20 MiB).
- **Relay:** accepts a `TunnelToken` beside node identities and applies H41's access stage for that host.
- **Docs build:** a Docusaurus plugin in `apps/docs` writes `*.md` twins from the page AST, `llms.txt`,
  `llms-full-<section>.txt`, `index.json`, `search.json`; `crates/plugins/docs` embeds the output directory.

## 5. Frontend

`packages/plugins/changesets`: `StagedBar` (count, Review, Discard), the review page on `PlanPreview`, Undo and
Rebase, the Changes tab. `packages/plugins/configsync`: Configuration page (binding form, mode explainer, drift
diff, pending plan, write-back pull request link), Sync admin page. `packages/plugins/devlink`: sessions and
tunnels. `packages/plugins/claims`: `/deploy` review and `/claim/:token`. `packages/dev-ui`: SolidJS, ≤ 150 KiB.

## 6. Tests

- **Unit:** project-file parser and merge patch (property: `parse(write(m)) == m`); `splice_block` golden files;
  staging classification over the action registry; puzzle and token codecs; each reader's key-path accounting.
- **Conformance:** H44's engine suites and the data-API suite against `sqlite` and `fs`; H42's plugin fixture
  against the RPC on the default, `node` and fake drivers; the readers' corpora (≥ 20 documents per format).
- **Integration (real Postgres, fakes for VCS, targets, edge, gateway):** every scenario of spec §2; crash injection
  in `configsync.plan`, `writeback`, `sync`, `changesets.apply` with undo; plan/apply property test (A-H48-8);
  ownership and prune matrix; claims rate limits and expiry on a fake clock; planted-secret scans of plans, pull
  request bodies, audit rows, support bundles and `.ever/dev/`.
- **E2E:** `ever-one dev` on the three OS runners against a `node-sandbox` reference (A-H48-2); the tunnel through
  `edge-sandbox`; the console staging flow with axe and keyboard checks; docs twins and search.
- **Load:** plan of a 200-resource file ≤ 2 s; 1,000 live claims with the expire sweep ≤ 1 s per run.

## 7. Phases

1. Contracts: `ConfigSections`, `Staging`, project-file parser, `splice_block` (A-H48-1, 7).
2. Staged changes on `changesets`: drafts, review, apply with group deploy, undo, rebase (A-H48-12).
3. Plan and apply from the CLI; bindings, ownership, prune; drift (A-H48-8, 9).
4. Round trip and the three modes; plan comments and apply on merge (A-H48-9, 10).
5. `ever-one dev`: supervisor, runtime host, `DevRuntime` RPC, `sqlite` engines, hot reload (A-H48-2, 3).
6. Dev sessions, remote bindings, leases, `env pull` (A-H48-4, 5).
7. Tunnel, log tail and sharing (A-H48-6).
8. Installation sync (A-H48-11).
9. Buttons and claims (A-H48-13).
10. Readers, client pull, bundle preview, adoption, checklist (A-H48-14, 15).
11. Docs bundle, twins, skills, `agent setup` (A-H48-16).
12. `init`, `link`, `status`, `open`, JSON test, `doctor`, support bundle, surfaces, console, docs pages (A-H48-17, 18).
