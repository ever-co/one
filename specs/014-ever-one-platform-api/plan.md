# Plan 014: how the plugins and the platform API are built

Spec: [spec.md](spec.md).

## 1. What goes where

- **The plugins** (spec §4.1): `crates/contracts/provisioner`, the six plugins, their composition and server
  features, the `ProvisionerBackends` resource and the development configuration.
- **The platform API** (spec §4.2): `crates/contracts/{platform-api,instance-proto}`,
  `crates/{platform-client,platform-fake,platform-conformance}`, the platform listener, the provisioner and
  inference-gateway routes and migrations, and `ever-one platform dev-ca|openapi`.

## 2. Crates and tiers

```text
T1  crates/contracts/provisioner     ever-one-provisioner-api      deps: ever-one-core, ever-one-platform-api, async-trait, serde, thiserror, time
T1  crates/contracts/platform-api    ever-one-platform-api         deps: serde, serde_json, time, rust_decimal, sha2, utoipa; feature `axum` (IntoResponse, extractor)
T1  crates/contracts/instance-proto  ever-one-instance-proto       deps: serde, serde_json, time, utoipa
T2  crates/platform-client           ever-one-platform-client      deps: ever-one-platform-api, reqwest (rustls), url, ulid
T2  crates/platform-fake             ever-one-platform-fake        deps: ever-one-platform-api (axum), ever-one-instance-proto, axum, tokio, rcgen, ulid, clap (bin)
T2  crates/platform-conformance      ever-one-platform-conformance deps: ever-one-platform-client, ever-one-platform-api; dev: ever-one-platform-fake
T4  crates/plugins/provisioner       deps: plugin-api, http-api, db, audit, core, provisioner-api, platform-api (axum)
T4  crates/plugins/provisioner-{k8s,hetzner,proxmox}  deps: plugin-api, provisioner-api
T4  crates/plugins/agent-runtime     deps: plugin-api, http-api, platform-api (axum)
T4  crates/plugins/inference-gateway deps: plugin-api, http-api, db, audit, core, platform-api (axum)
T5  crates/server                    + the six plugin features, the platform listener (tokio-rustls, hyper-util, x509-parser), dev-ca (rcgen)
```

Same-tier edges (`provisioner-api → platform-api`, `platform-conformance → platform-client`) are non-plugin
and acyclic, which the tier check allows. `platform-fake` does not depend on the conformance crate (the
conformance crate's tests depend on the fake), so there is no cycle.

## 3. The plugin HTTP contract's platform method

`ever_one_http_api::HttpSurface::platform_router(&self) -> Option<axum::Router>` — default `None`; the `Arc`
blanket impl forwards it. The plugin contract has `Capability::PlatformApi`; the server merges every `Some`
of a plugin that declares it at the platform listener's root and logs (and skips) one that does not. The
public router is unchanged (a surface whose `router()` is empty nests nothing).

## 4. The platform listener (`crates/server/src/platform.rs`)

- Config (`Config::platform: Option<PlatformListener>`): `ONE_PLATFORM_BIND`, `ONE_PLATFORM_TLS_CERT`,
  `ONE_PLATFORM_TLS_KEY`, `ONE_PLATFORM_CLIENT_CA`, `ONE_PLATFORM_ENV`, `ONE_PLATFORM_TRUST_DOMAIN`. Any of the
  first five without the others fails the boot by name.
- rustls `ServerConfig` with the `ring` provider chosen explicitly (the tree has two), `WebPkiClientVerifier` over
  the caller CA with `allow_unauthenticated()`, ALPN `h2` + `http/1.1`.
- Accept loop: `tokio_rustls::TlsAcceptor` → peer certificate → `x509_parser` URI SANs → `CallerIdentity` (or
  the reason it is missing) → a `tower::service_fn` that inserts it into every request of the connection →
  `hyper_util::server::conn::auto::Builder::serve_connection_with_upgrades`. A handshake failure is logged at
  debug and dropped. Cancellation stops accepting; connections drain for up to 10 s.
- Router: the merged plugin routers, a problem+json `404` fallback, a layer that answers `401 unauthorized` when
  the request carries no valid `CallerIdentity`, a 1 MiB body limit, `TraceLayer`, `CatchPanicLayer`.

## 5. Storage (real Postgres)

`p_provisioner` (migration `20261024100000_platform_tenants.sql`):

```sql
CREATE TABLE p_provisioner.tenants (
  caller text NOT NULL, tenant_id text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (caller, tenant_id));
CREATE TABLE p_provisioner.tenant_quotas (
  caller text NOT NULL, tenant_id text NOT NULL,
  max_machines integer NOT NULL, max_running integer NOT NULL, max_vcpu integer NOT NULL,
  max_concurrent_provisioning integer NOT NULL, max_machine_eur_month numeric(12,2), direct_ssh boolean NOT NULL,
  version bigint NOT NULL, updated_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (caller, tenant_id), FOREIGN KEY (caller, tenant_id) REFERENCES p_provisioner.tenants);
CREATE TABLE p_provisioner.target_policies (
  caller text NOT NULL, tenant_id text NOT NULL, client_id text NOT NULL DEFAULT '',  -- '' = the tenant layer
  policy jsonb NOT NULL, version bigint NOT NULL, updated_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (caller, tenant_id, client_id), FOREIGN KEY (caller, tenant_id) REFERENCES p_provisioner.tenants);
CREATE TABLE p_provisioner.idempotency (
  caller text NOT NULL, key text NOT NULL, request_hash text NOT NULL,
  status smallint NOT NULL, response jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (caller, key));
```

`p_inference_gateway` (migration `20261024100000_inference_tenants.sql`): `tenants (caller, tenant_id)` and
`policies (caller, tenant_id, scope tenant|client|group, scope_id, policy jsonb, version, updated_at)` plus its
own `idempotency` table of the same shape. Idempotency rows older than 30 days are ignored on read and deleted
lazily (an indexed `DELETE`, at most once an hour per process), so no schedule or job capability is needed. A
write and its idempotency row commit in one transaction (an advisory lock per `(caller, key)` serialises
retries; the operation runs in a savepoint so a non-retryable refusal is stored without its partial writes).
Every write goes in one transaction with its `ever_one_audit::record` row
(`Principal::System`, `data: {caller, tenant_id, subject}`), action `provisioner.quota_set`,
`provisioner.policy_set`, `inference-gateway.policy_set`.

## 6. Policy engine (`ever_one_platform_api::policy`)

Pure functions over (platform default, tenant policy, client policy, mode, request, targets, usage):
`effective_policy()` (intersection of allowed sets, min of ceilings, `vm` wins, defaults by precedence client
override → client → tenant override → tenant → platform), `place()` (PS §2C steps 2–5, recording the first
filter that empties the candidate set as the denial reason), `rate_card_price()`. Unit tests cover each PS §2C
rule and AT-24's cases.

## 7. Tests

| Layer | Where | Database |
|---|---|---|
| unit: error table, policy engine, SPIFFE parsing, id validation, frames round trip | the contract crates | none |
| golden: OpenAPI documents, frame catalogue (`UPDATE_GOLDEN=1` rewrites) | `platform-api`, `instance-proto` | none |
| backends: enablement, isolation defaults | each backend crate | none |
| conformance vs fake | `platform-conformance/tests/fake.rs` (embedded fake on `127.0.0.1:0`) | none |
| conformance vs real | `crates/server/src/e2e/platform.rs`: the assembled app, the real listener on `127.0.0.1:0` with a test CA from `rcgen`, two callers + anonymous | **real Postgres** (`DATABASE_URL`, skipped with a message when unset) |
| mTLS refusals, caller-scoped rows, audit rows | `e2e/platform.rs` | real Postgres |
| boot | `ever-one plugins`, `ever-one serve` with the dev config + `ONE_PLATFORM_*` from `dev-ca`, `curl --cert` | local Postgres |

## 8. CI

The `rust` job runs fmt, the tier check, clippy, `cargo test --workspace` (with Postgres), the
`--no-default-features` build and `cargo deny`; the crates of this spec are workspace members, so all of it covers
them. A named step after the tests, **"platform contract (spec 014)"**, re-runs the golden-document tests and both
conformance runs by name, so a contract break is visible as its own red step.

## 9. Turning it off

The platform listener runs only when `ONE_PLATFORM_BIND` is set; without it the plugins serve nothing. Their
migrations only create the two plugin schemas. `ever-one` never drops a schema, and an unused schema is
harmless.
