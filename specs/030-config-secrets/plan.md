# Plan H09: configuration and secrets

Spec: [spec.md](spec.md). Constitution check: spec §9.

## 1. Data model

```sql
-- p_secrets (the existing plugin's schema)
CREATE TABLE p_secrets.variables (
  id TEXT PRIMARY KEY,                                   -- var_<ulid>
  workspace_id TEXT NOT NULL,
  scope TEXT NOT NULL CHECK (scope IN ('workspace','project','environment','resource')),
  project_id TEXT, environment_id TEXT, environment_name TEXT, resource_id TEXT,
  name TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('plain','secret','reference','generated','external','file')),
  value_sealed TEXT,                                     -- plain values / plain file content (Sealer, AAD = row address)
  backend TEXT,                                          -- secret, generated, secret file: 'ever' | 'openbao' | …
  legacy_address JSONB,                                  -- mirrored Zero secrets: {scope, environment, name}
  external JSONB,                                        -- {binding, path, key}
  expression TEXT, generator JSONB, file JSONB,          -- file: {mount_path, mode, uid, gid, render, secret}
  phase TEXT NOT NULL DEFAULT 'runtime' CHECK (phase IN ('runtime','build','both')),
  inherit BOOLEAN NOT NULL DEFAULT false, multiline BOOLEAN NOT NULL DEFAULT false,
  literal BOOLEAN NOT NULL DEFAULT false, required BOOLEAN NOT NULL DEFAULT false,
  description TEXT, position INT NOT NULL DEFAULT 0, version BIGINT NOT NULL DEFAULT 1,
  created_by TEXT, updated_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  CHECK ((scope = 'workspace'   AND project_id IS NULL AND environment_id IS NULL AND resource_id IS NULL)
      OR (scope = 'project'     AND project_id IS NOT NULL AND environment_id IS NULL AND resource_id IS NULL)
      OR (scope = 'environment' AND environment_id IS NOT NULL AND resource_id IS NULL AND environment_name IS NULL)
      OR (scope = 'resource'    AND resource_id IS NOT NULL AND environment_name IS NULL))
);
CREATE UNIQUE INDEX variables_name ON p_secrets.variables
  (workspace_id, scope, coalesce(project_id,''), coalesce(environment_id,''), coalesce(environment_name,''),
   coalesce(resource_id,''), name) WHERE deleted_at IS NULL;
CREATE INDEX variables_resource ON p_secrets.variables (resource_id) WHERE deleted_at IS NULL;
CREATE INDEX variables_environment ON p_secrets.variables (environment_id) WHERE deleted_at IS NULL;

CREATE TABLE p_secrets.bindings (                        -- external secret managers
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, backend TEXT NOT NULL, label TEXT NOT NULL,
  config JSONB NOT NULL, credential_sealed TEXT, assignments JSONB NOT NULL DEFAULT '[]',
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE TABLE p_secrets.external_versions (               -- last seen version per referenced key
  binding_id TEXT, path TEXT, key TEXT, version TEXT, checked_at TIMESTAMPTZ, PRIMARY KEY (binding_id, path, key)
);
CREATE TABLE p_secrets.drift (resource_id TEXT PRIMARY KEY, config_hash TEXT NOT NULL, names TEXT[] NOT NULL,
  since TIMESTAMPTZ NOT NULL DEFAULT now());

-- p_secrets_ever (the existing backend)
CREATE TABLE p_secrets_ever.secret_versions (
  workspace_id TEXT, scope TEXT, environment TEXT, name TEXT, version BIGINT,
  sealed_key TEXT NOT NULL, sealed_value TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (workspace_id, scope, environment, name, version)
);
ALTER TABLE p_secrets_ever.secret_values ADD COLUMN IF NOT EXISTS version BIGINT NOT NULL DEFAULT 1;
```

Backfill (expand-only): one `secret` variable row per existing `(workspace, scope, environment, name)` known to the
selected backend's `list`, with `legacy_address`; nothing is dropped or moved. Every sealed column is declared in
`sealed_columns()` so `ever-one reseal` covers it. Version pruning: daily schedule keeps 10 versions and 30 days.

## 2. Contracts

- `crates/contracts/secrets`:
  - `SecretTarget { …, slot: Option<String> }` (`#[serde(default)]`), `scope_key()` returns `<ws>/<slot>` when set.
  - `SecretsBackend` defaults: `resolve_ref`, `list_keys`, `resolve_version(target, env, name, version)`,
    `current_version` — all `Unsupported` by default; `secrets-ever` implements versions.
  - `resolve_versions(reads)`: many values at their pinned versions (a gone one: the current value, told as
    expired), in order. By default one at a time (`resolve_one_version`); `secrets-ever` reads a batch in two
    queries, so the resolver reads a page of a workspace's values together instead of once per value.
  - `config` module: `Expr` AST + `parse(&str) -> Result<Expr, ParseError>` (hand-written, linear), `ConfigResolver`
    trait + slot (`resolve(ResolveRequest) -> ResolvedConfig`), `ResolvedConfig { env, files, config_hash, sources }`,
    `SecretRef { backend, address, version }`.
  - `redact` module: `Redactor` (Aho–Corasick over values and their encodings; `aho-corasick` MIT/Unlicense used
    under MIT), streaming-safe across chunk boundaries (keeps a tail of `max_len − 1` bytes).
- `crates/contracts/resources`: `KindRegistration.outputs: &'static [OutputDecl]`, `OutputDecl { name, secret }`;
  a kind's `outputs(resource, env) -> Map<name, OutputValue>` hook (plain value or `SecretRef`).
- `crates/contracts/node-proto` (H04): command `config.lease { release_id, process } → { env, files }` (values in
  the frame, never logged); the agent's `logs` pipeline takes a `Redactor`.

## 3. Resolution algorithm (`secrets::resolve`)

1. Load candidate rows for (workspace, project, environment, environment name, resource) in one query ordered by
   precedence; keep the first per name; drop shared (workspace/project) rows that are neither `inherit` nor referenced.
2. Parse expressions; build a dependency graph (names and outputs); topological order; cycle → error with the path.
3. Evaluate: plain parts concatenated; outputs through `ResourceKinds` hooks (same environment; cross-project via the
   `ProjectDirectory` permission check); external keys through `SecretsBackends::resolve_ref` **only to learn the
   version** (the value is fetched again by the lease); generated values through the backend.
4. Mark secret any value with a secret input; produce `EnvVar::Value` or `EnvVar::Secret(SecretRef)`.
5. Add predefined `EVER_ONE_*` and `PORT`; apply limits (decision 6); compute `config_hash` = SHA-256 over the
   canonical list of `(name, plain value | secret address + version)`.

## 4. Programs and schedules (H02)

| Name | Kind | Behaviour |
|---|---|---|
| `secrets.drift` | consumer of `variables.changed` + schedule every 5 min | recompute `config_hash` of affected resources; upsert/delete `p_secrets.drift`; emit `config.drifted`; apply the resource's policy by calling H10's `DeployRequests` slot (`trigger: config`) |
| `secrets.external_poll` | schedule every 15 min | for referenced external keys: `current_version` (claim → call → write, no transaction across the call) |
| `secrets.versions_prune` | schedule daily | keep 10 versions / 30 days in `secrets-ever` |
| `secrets.generate` | inside the `set` action | CSPRNG value → backend `set` → row, one transaction for the row; the backend write is idempotent by `(slot, version)` |

## 5. Providers

`secrets-openbao`: KV v2 `GET /v1/<mount>/data/<path>?version=n`, metadata for versions; token or Kubernetes auth.
`secrets-doppler`: config secrets by name (versions = config's `updated_at` ETag). `secrets-aws`: `GetSecretValue`
(VersionId), `GetParameter` (version). `secrets-gcp`: `AccessSecretVersion`. `secrets-azure`: `GetSecret` (version).
`secrets-infisical`: `/api/v3/secrets/raw/{name}` with a machine identity token. Each has `outbound_hosts` declared
(operator-named endpoints use `"*"` with `outbound::public` on hosted), a fake in tests, and a live-tier case skipped
without credentials.

## 6. Frontend (`packages/plugins/secrets`)

Variables tab per resource (table with source chips, kind icons, phase badges, reveal for plain values only, drift
banner with "Deploy"), the `.env` bulk editor (CodeMirror 6, MIT: autocomplete of names, `${{ }}` scopes, resource
outputs, external keys), environment and project variable pages with "used by" counts, the bindings page (assignments,
key browser showing names only), import dialog with dry-run diff.

## 7. Tests

Unit: parser (fuzz, cycles, secrecy propagation), `.env` grammar fixtures, generators (length, charset, uniqueness),
redactor (chunk boundaries, encodings), name rules. Integration (real Postgres): precedence property test, backfill
on the seeded corpus (A-H09-1), drift detection, version pinning and expiry, leases (authorised node vs not). Sandbox:
tmpfs files, build-layer scan with BuildKit (with H11). Planted-value scan across schemas (A-H09-3).

## 8. Phases

1. Contract (`slot`, versions, parser, resolver slot, redactor) + `variables` table + backfill (A-H09-1, 4).
2. Variables CRUD, scopes, precedence, outputs, references, predefined values; resolver used by H01 releases
   (A-H09-2, 3, 5).
3. Generated values, files, leases, build phase (with H11) (A-H09-6, 7, 8).
4. `secret_versions`, drift, policies, rotation (A-H09-10, 13).
5. External bindings: OpenBao, Doppler, then AWS, GCP, Azure, Infisical (A-H09-9).
6. Import/export, redaction in agents, console, docs (`docs/platform/variables.md`, `secrets.md` updated)
   (A-H09-11, 12, 14).
