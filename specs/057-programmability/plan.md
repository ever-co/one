# Plan H36: programmability

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

Core (`crates/server` migrations, core set):

```sql
CREATE TABLE one_idempotency (
  key TEXT NOT NULL, principal TEXT NOT NULL, route TEXT NOT NULL,
  request_sha256 TEXT NOT NULL, status INT NOT NULL, response JSONB NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (principal, key));
CREATE INDEX one_idempotency_age ON one_idempotency (created_at);   -- pruned after 24 h
```

Plugin `webhooks` (expand-only migration):

```sql
ALTER TABLE p_webhooks.endpoints
  ADD COLUMN project_id TEXT,                               -- NULL = workspace endpoint
  ADD COLUMN scope TEXT NOT NULL DEFAULT 'workspace' CHECK (scope IN ('workspace','project','instance')),
  ADD COLUMN filter_projects TEXT[] NOT NULL DEFAULT '{}',
  ADD COLUMN filter_environments TEXT[] NOT NULL DEFAULT '{}',
  ADD COLUMN filter_resources TEXT[] NOT NULL DEFAULT '{}',
  ADD COLUMN target JSONB NOT NULL DEFAULT '{"kind":"url"}',   -- or {"kind":"action","name":…,"input_map":{…}}
  ADD COLUMN batch BOOLEAN NOT NULL DEFAULT false;            -- high-volume types (object.*) only
ALTER TABLE p_webhooks.messages
  ADD COLUMN seq BIGINT, ADD COLUMN subject TEXT, ADD COLUMN project_id TEXT, ADD COLUMN read_permission TEXT;
CREATE INDEX messages_cursor ON p_webhooks.messages (workspace_id, created_at, id);
CREATE INDEX deliveries_subject ON p_webhooks.deliveries (endpoint_id, status, created_at)
  WHERE status = 'pending';
```

Messages are now written for every catalogued event (endpoint or not) and pruned after 7 days by a schedule;
deliveries keep their existing retention.

## 2. Contracts and core changes

- `crates/plugin-api::actions`: `fn agent_allowed(&self) -> bool { true }`, `fn toolset(&self) -> &'static str`
  (default: the name's plugin prefix); `invoke` checks `admin:*` permissions through the `Staff` slot and refuses a staff
  API key older than 24 h; `ActionRegistry::catalogue()` returns `ActionInfo` + `x-ever-*` data.
- `crates/http-api`: `PluginRouter = utoipa_axum::router::OpenApiRouter<AppState>` with `split_for_parts()` feeding
  `HttpSurface::router()` and `openapi()`; macro `action_route!(path, Action)` generating the thin handler that
  deserialises, calls `invoke`, maps `OneError` to problem+json, and stamps `x-ever-action`; layers
  `IdempotencyLayer`, `RateLimitLayer`, `DeprecationLayer`.
- `crates/contracts/webhooks`: `EndpointTarget { Url, Action { name, input_map } }`. The catalogue is read from
  `crates/contracts/notify::NotifyEvents` (H17) merged with the existing `CATALOGUE`; nothing new to register.
- Action targets run through `invoke` as an H23 token bound to the endpoint creator (narrowed to the action's
  permission); every event carries `cause { endpoint_id, depth }` so chains stop at depth 3.
- `crates/contracts/resources`: `ObjectResolvers` (prefix → resolver returning `ObjectRef`).
- `crates/server::surfaces`: route enumeration (from the merged `OpenApiRouter` parts), exemptions file, matrix builder
  (actions × REST × CLI path × MCP name × SDK names × console page ids from `apps/app/one.plugins.json` page manifests ×
  IaC annotations), `ever-one surfaces matrix` and `ever-one actions --json`.

## 3. Generators and clients

- `tools/sdkgen` (Rust binary, workspace member under `tools/`): parses OpenAPI 3.1 (`serde_json` into utoipa's
  `OpenApi` type) and the catalogue; emits TypeScript (`src/gen/{types,actions,rest}.ts`) and Rust
  (`src/gen/{types,actions,rest}.rs`); deterministic ordering; `UPDATE_GOLDEN=1` to refresh.
- `crates/sdk`: runtime pieces by hand (`Client`, auth, retries, idempotency, `Page<T>` iterator, `Problem`), generated
  modules included.
- `packages/sdk/one-sdk`: same split; reuses `@ever-one/api-client`'s problem module by copy at generation time (no
  runtime dependency).
- `crates/one-cli`: clap tree built from the catalogue (`clap::Command` at run time), aliases, contexts
  (`~/.config/ever-one/contexts.toml`), keychain (`keyring`), outputs, `--wait` (polls `GET /v1/programs/{id}` or follows
  SSE topic `programs`), `apply` (H01 import + diff), `events`, `mcp stdio`.
- `crates/iac-provider`: `proto/` (our protocol schema), `server.rs` (tonic services `Provider`), `handshake.rs`
  (magic cookie, `rcgen` certificate, stdout line), `schema.rs` (generated from OpenAPI `x-ever-iac` + kind schemas at
  build time by `build.rs`), `resources/*.rs` (CRUD + import on `ever-one-sdk`), `wait.rs` (generation/phase wait).
- `tools/openapi-diff`: compares two documents and classifies changes (breaking / additive).

## 4. Programs

No new program. `--wait` and the provider follow the programs other specs start (H02 timelines). The `webhooks.deliver`
job gains the per-subject ordering check (decision 17) inside its existing claim.

## 5. Conversion order (decision 1)

1. Hosting-facing: `projects`, `deployments`, `domains`, `compute`, `secrets`, `logs`, `webhooks`, `hosting`, `apps`, and
   every H-spec plugin as it is built (they are born converted).
2. Account and team: `teams`, `account`, `notifications`, `integrations`, `billing`, `sso-oidc`, `search`, `flags-db`.
3. The rest (`console`, `surfaces`, `assistant`, `collaboration`, `admin` as staff actions, …). The `undocumented` list
   shrinks with each plugin converted and is empty at the end (A-H36-1).

## 6. Frontend

`packages/plugins/webhooks`: filters, project endpoints, event catalogue browser (from `/v1/webhooks/event-types`), the
per-subject ordering note. Workspace "API" page (`packages/plugins/account` or the shell's settings): keys, the OpenAPI
link, CLI install command, MCP connection string with toolsets. No new framework: SolidJS pages in existing plugins.

## 7. Tests

- Surface: planted route and planted action fixtures (controls), pairwise REST/action audit equality.
- Webhooks: a receiver built on a Standard Webhooks verifier crate in tests; ordering under injected 5xx; filter matrix.
- SDK: TypeScript (vitest) and Rust integration suites against `crates/server` e2e app on `compute-fake`.
- CLI: snapshot of `--help` for generated commands; JSON goldens; exit codes.
- Provider: acceptance tests driving `tofu` (test-only) in a temp dir against the e2e server; live tier runs `terraform`.
- MCP: JSON-RPC e2e for toolsets, resources, prompts, truncation; stdio bridge through a pipe.
- Budgets: catalogue and events endpoints on the seeded corpus (`ever-one loadtest`).

## 8. Phases

1. Core: `OpenApiRouter` helpers, `action_route!`, surfaces module and exemptions, matrix command (A-H36-1, 2, 3).
2. Actions for REST-only plugins + staff path + agent-forbidden flag (A-H36-3, 4, 5).
3. Conventions: idempotency, rate limits, deprecation, openapi-diff, the every-prefix test of H25's
   `/v1/resources/objects` (A-H36-6, 7, 14).
4. Webhooks registry, filters, ordering, `/v1/webhooks/events` (A-H36-8, 9).
5. Generator + SDKs (A-H36-10).
6. CLI (A-H36-11).
7. Provider + `ever-one apply` (A-H36-12).
8. MCP toolsets, resources, prompts, stdio (A-H36-13); budgets (A-H36-15); docs generation.
