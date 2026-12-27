# Plan 021

Spec: [spec.md](spec.md). Data model: [data-model.md](data-model.md).
Contracts: [ever-app.schema.json](contracts/ever-app.schema.json), [api.md](contracts/api.md),
[cli.md](contracts/cli.md). Quickstart: [quickstart.md](quickstart.md).

## Phases

1. **v1:** the `apps` plugin (schema and validator, manifest types, checks, render, README, the routes and
   `p_apps.apps`); `ever-one apps validate | render | schema`; the `admin:apps` scope; Acme Shop's manifest and its
   committed render; the unit, integration (binary) and e2e tests.
2. **A deploy**, outside this repository: render into a checkout of the GitOps repository, follow the README's hand
   steps per environment, commit.
3. **Follow-ups:** more manifests; the console catalogue page (`packages/plugins/apps`).

## Technical approach

- **Contract first.** The JSON Schema is written by hand and is the source of truth; the Rust types mirror it, and
  a document reaches the types only after the schema passed (`validate::check_manifest`). The cross-checks then
  run on the types, where references between fields are easy to follow.
- **A validator for the subset the schema uses**, in the plugin crate (no new dependency, constitution II), that
  refuses to compile a schema with any keyword it does not implement. Its unit tests make every keyword fail once.
- **The render is a pure function** of the manifest and the environment, returning `path → contents`. Every
  output byte is deterministic (the crate's own JSON printer: fixed key order, Biome's layout), so the Acme Shop
  render is committed and compared file for file, and `--check` can guard a GitOps folder in CI.
- **The objects follow the fleet's pattern for hand-written app folders**, including the
  sync wave of the ConfigMap and the ExternalSecret, the probes' thresholds and the pod security context, so a
  rendered app reviews like a hand-written one.
- **The plugin** follows the house pattern (`flags-db` for staff routes): `OnceLock` deps set at `init`, a router
  that is empty before `init` (for the OpenAPI listing), staff checks through the `staff` contract, the write and
  its audit row in one transaction, configuration validated in `configure`.
- **The CLI** lives in `crates/server` like `ever-one platform` and `ever-one provision`: handled before the
  configuration is read, so it needs no database; behind the `plugin-apps` feature, with a stub that says so.

## Test strategy

- **Unit** (`cargo test -p ever-one-plugin-apps`): the schema compiles and equals the spec's copy; each validator
  keyword fails; an unknown keyword, an unresolvable `$ref` and a look-around pattern are refused; Acme Shop is valid;
  31 known-bad mutations each fail with their pointer, with a near-miss control; the committed render equals the
  renderer (`UPDATE_GOLDEN=1` rewrites it); pod security, SSE annotations, planned routes, the Application's
  image tracking, namespaces and the kustomization's list; the JSON printer's layout; directory loading and its
  failure on the committed bad manifests.
- **CLI** (`cargo test -p ever-one-server --bin ever-one apps`, `--test apps_cli`): validate's exit codes and
  messages, render into a scratch folder, `--check` against the fixture and against an edited file, an unknown
  environment, `schema`, on the built binary.
- **e2e** (`cargo test -p ever-one-server --bin ever-one e2e::apps`, real Postgres): the public catalogue from the
  directory, 401/404/403/200 on the staff reads, the render over the API equal to the fixture, 409/201/200/400 on
  registration, the audit rows.
- **Gates:** `cargo fmt`, `cargo clippy --all-targets -D warnings` (apps, admin, server), `node
  tools/check-crate-tiers.mjs`, `cargo check -p ever-one-server --no-default-features`, `biome check` on the
  committed JSON.

## Constitution check

See spec §10. No principle is waived.
