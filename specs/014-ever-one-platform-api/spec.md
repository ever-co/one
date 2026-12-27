# Spec 014: Ever One platform plugins and the platform API contract

**Parents:**
- program [`README.md`](../ever-one-platform/README.md) §2 (the contract), §3 (boundaries), §4 (where the code goes);
- [`provisioning-spec.md`](../ever-one-platform/specs/provisioning-spec.md) (PS) §1, §2A (§2A.3 is the Provisioner
  API), §2B (tenancy), §2C (targets and target policy), §3.1 (the backend trait), §3.4 (errors), §3.8
  (`provisioner-k8s`), §9.2 (quotas), §12 (AT-16, AT-19, AT-22, AT-24);
- [`instance-agent-spec.md`](../ever-one-platform/specs/instance-agent-spec.md) (IA) §0A (the Runtime API,
  `instance-proto`), §3.3 (enrollment), §7.1 (frames), §9.1 (meter events), §10.1 (health);
- [`inference-gateway-spec.md`](../ever-one-platform/specs/inference-gateway-spec.md) (IG) §3.2 (the Inference API);
- constitution I (everything is a plugin), II (permissive licences), VI–VIII, XII.

---

## 1. The parts

| Piece | Kind (tier) | What it is | Part |
|---|---|---|---|
| `crates/contracts/provisioner` (`ever-one-provisioner-api`) | contract (T1) | the **backend seam**: the `Provisioner` trait of PS §3.1, `ProvisionError` (PS §3.4), and the `ProvisionerBackends` registry backend plugins register into. Internal to Ever One: callers never link it | plugins |
| `crates/plugins/provisioner` | plugin (T4) | the Provisioner API host: tenants, quotas, target policy, targets, capacity, machine requests (PS §2A.3) on the platform listener | plugins, platform API |
| `crates/plugins/provisioner-k8s` | plugin (T4) | Kubernetes backend; **default isolation `sandbox` = one gVisor pod per instance** (`runtimeClassName: gvisor`), `vm` (KubeVirt) only when configured | plugins |
| `crates/plugins/provisioner-hetzner` | plugin (T4) | Hetzner Cloud backend ([spec 015](../015-agent-machines-v0/spec.md)) | plugins |
| `crates/plugins/provisioner-proxmox` | plugin (T4) | Proxmox VE backend ([spec 015](../015-agent-machines-v0/spec.md)) | plugins |
| `crates/plugins/agent-runtime` | plugin (T4) | the runtime's release channel (`GET /v1/runtime-releases`); the machine binary itself is [spec 016](../016-agent-runtime-v0/spec.md) | plugins, platform API (route) |
| `crates/plugins/inference-gateway` | plugin (T4) | the Inference control API host (IG §3.2) on the platform listener; the data plane is [spec 017](../017-inference-gateway-v0/spec.md) | plugins, platform API |
| `crates/contracts/platform-api` (`ever-one-platform-api`) | contract (T1) | the **wire contract** of the Provisioner API v1 and the Inference control API v1: request/response types, tenants, quotas and target policy as first-class resources, the one problem+json error set, caller identity (SPIFFE), the pure target-policy engine, the OpenAPI documents | platform API |
| `crates/contracts/instance-proto` (`ever-one-instance-proto`) | contract (T1) | the **Runtime API** (IA §0A): one mTLS WebSocket `/v1/instance/link` with its frame catalogue, `/meter-events`, `/uploads`, `/github/token`, `/cert/renew`, `/secrets/lease`, the public `/enroll` and its one error set (`enrollment_refused` + reason codes); the OpenAPI document and the frame catalogue | platform API |
| `crates/platform-client` (`ever-one-platform-client`) | library (T2) | the Rust client Ever Ops' `platform-ever-one` plugin consumes (mTLS client identity per consumer) | platform API |
| `crates/platform-fake` (`ever-one-platform-fake`) | library + binary (T2) | **`platform-fake`**: the Provisioner and Inference APIs in memory, embeddable in tests or run standalone | platform API |
| `crates/platform-conformance` (`ever-one-platform-conformance`) | library (T2) | the **one conformance suite**: run against the fake and against the real service | platform API |
| `crates/server` | binary (T5) | the **platform listener** (mTLS, client certificates per consumer), `ever-one platform dev-ca` and `ever-one platform openapi` | platform API |

"Plugins" is §2.1 and §4.1; "platform API" is §2.2–2.4 and §4.2.

This spec defines the plugins, the contract and the listener. Machines, images and exports are specified
elsewhere: the Hetzner and Proxmox backends in [spec 015](../015-agent-machines-v0/spec.md), identity, readiness,
hibernation and cost in [spec 018](../018-provisioner-v1/spec.md), exports in
[spec 019](../019-export-before-destroy/spec.md), the runtime binary in spec 016 and inference in spec 017. An
operation that the chosen backend, or the installation, does not implement answers **`501 not_implemented`**
(decision 9): nothing is faked.

---

## 2. Decisions

### 2.1 The plugins

1. **Six plugins, one id each** (constitution I; ids are the crate suffix, the schema, the feature and the route
   owner): `provisioner`, `provisioner-k8s`, `provisioner-hetzner`, `provisioner-proxmox`, `agent-runtime`,
   `inference-gateway`. Each is a cargo feature of `ever-one-server` (`plugin-<id>`), **in the default set**, so
   `cargo test` builds and tests them; each is assembled in `composition.rs` like every other plugin. No plugin
   depends on another (the tier check): backends meet the provisioner through `ever-one-provisioner-api`.
2. **Backends are inert until enabled.** `provisioner-k8s`, `provisioner-hetzner` and `provisioner-proxmox`
   register their backend into `ProvisionerBackends` only with `{"<id>": {"enabled": true}}` in
   `ONE_PLUGIN_CONFIG` (the `deploy-fake` pattern); otherwise they start, register nothing and stay out of every
   placement. `provisioner`, `agent-runtime` and `inference-gateway` are on by default but serve **only on the
   platform listener** (decision 6), which exists only when `ONE_PLATFORM_BIND` is set: a default boot exposes
   nothing new on the public listener and runs only their migrations.
3. **Config per plugin** (validated in `configure`, documented by `config_schema`, boot fails on a bad value).
   The keys below are this spec's; specs 015–019 add the keys their backends need:

   | Plugin | Keys (default) |
   |---|---|
   | `provisioner` | `callers` (`{}`): the registered callers, `{"<caller>": {"required_labels": [..]}}`; `platform_targets` (`[]`): the installation's platform targets (PS §2C `TargetSpec` without credentials, plus `target_id`, `admits`, `regions`); `default_policy`: the platform default target policy (PS §2C: `allowed_backends: ["hetzner"]`, `default_backend: "hetzner"`, `k8s_isolation: "sandbox"`); `default_quota`: a new tenant's quota (`10 / 8 / 40 / 3`, no spend cap); `global_max_machines` (`500`) |
   | `provisioner-k8s` | `enabled` (`false`), `runtime_class` (`"gvisor"`), `kubevirt` (`false`), `default_isolation` (`"sandbox"`; `"vm"` is refused unless `kubevirt` is true) |
   | `provisioner-hetzner` | `enabled` (`false`) |
   | `provisioner-proxmox` | `enabled` (`false`) |
   | `agent-runtime` | `releases` (`[]`): the published runtime releases (`{version, url, sha256, minisig, stage, open_since}`, IA §10.3) |
   | `inference-gateway` | `callers` (`[]`): the callers registered for the Inference API |

4. **Zero bytes to the browser.** None of the six has a frontend half: there is no `packages/plugins/*` package,
   no route on the public listener's SPA, and the existing `--no-default-features` CI build proves the server
   builds without them. A disabled backend contributes nothing; a removed feature removes its code and
   migrations.
5. **Names.** Deployables `ever-one-provisioner` and `ever-one-inference-gateway`; label prefix
   `one.ever.co/`; metric prefix `co_`. **One image**: both deployables run the `ghcr.io/ever-co/ever-one` image
   (one binary, plugins as features) with their own configuration; a separate `ever-one-provisioner` image would
   be byte-identical, so none is built. The runtime binary keeps its working name `ever-instance-agent` and the wire names
   `ever-instance.v1` / `ever-tech.meter.v1` until PS's single mechanical rename of the wire-level identifiers.

### 2.2 The platform API

6. **A platform listener, separate from the public one.** The Provisioner, Inference and runtime-release routes
   are internal, mTLS-only APIs (PS §2A.1, IG §3.2). They are served by the same `ever-one serve` process on a
   second listener, `ONE_PLATFORM_BIND` (e.g. `0.0.0.0:9443`), never on `ONE_BIND`:
   - TLS 1.3/1.2 with rustls (the workspace's one TLS stack); server certificate `ONE_PLATFORM_TLS_CERT` /
     `ONE_PLATFORM_TLS_KEY`; **client certificates verified against the caller CA** `ONE_PLATFORM_CLIENT_CA`;
   - the caller's identity is the client certificate's URI SAN **`spiffe://<trust domain>/caller/<caller>/<env>`**
     (trust domain `ONE_PLATFORM_TRUST_DOMAIN`, default `one.ever.co`); a certificate for another environment than
     `ONE_PLATFORM_ENV` (`dev` \| `stage` \| `prod`, required with the listener) is refused, so a dev
     certificate never reaches prod;
   - routes come from a new optional method of the plugin HTTP contract, `HttpSurface::platform_router()`, merged
     at the listener's root (`/v1/…` for the Provisioner API, `/control/v1/…` for the Inference API), and only for
     plugins whose manifest declares the new capability `Capability::PlatformApi` (least privilege: a surface the
     plugin did not declare is not mounted); a plugin that is not compiled in contributes nothing;
   - a connection without a client certificate is accepted at TLS and answered **`401 unauthorized`** on every
     route (so the contract's 401 is observable); a certificate that does not chain to the caller CA fails the
     handshake; an authenticated caller the plugin has not registered gets **`403 forbidden`** (PS §3.4);
   - the tailnet source check of PS §2A.1 (`tailscale whois`) is a deployment control, not code here.
7. **Callers are registered by Ever One staff in plugin configuration** (PS §2A.1 "registered by Ever One staff
   or the self-hosting operator"): `provisioner.callers` and `inference-gateway.callers`. There is no staff API
   for callers. `ever-one platform dev-ca` mints a **test CA**, a server certificate and one client certificate per
   named caller for development (decision 21); production certificates come from the caller CA
   (`pki_callers`, 30-day TTL, renewed at ⅔, PS §2A.1).
8. **Tenants, quotas and target policy are first-class and caller-scoped** (PS §2A.1, §2B, §2C, §9.2):
   - a tenant is `(caller, tenant_id)`; the first `PUT …/quota` or `PUT …/target-policy` creates it; another
     caller naming the same id addresses **its own** tenant, and a tenant id a caller never created answers
     **`404 not_found`**;
   - `TenantQuota` (`max_machines`, `max_running`, `max_vcpu`, `max_concurrent_provisioning`,
     `max_machine_eur_month`, `direct_ssh`) is stored per tenant, defaults from `provisioner.default_quota`,
     answered with the current `used` figures; quota **0** is valid (a suspended tenant);
   - `TargetPolicy` is stored per tenant and per client, **versioned** (the server assigns `version`; a `version`
     in the body is a compare-and-set precondition answered `409 conflict {reason: version_mismatch}`), and
     validated on write (unknown backends, a default outside its allowed set, `nodes` before an audit of the
     Nodes stack passes, unknown residency codes → `422 invalid_request`);
   - every write is **audited** in `one_audit` with the caller, the tenant and the caller's human subject from
     the optional `X-Caller-Subject` header (PS §2C "audited with the caller's human subject");
   - the effective policy and the candidate order follow PS §2C steps 1–6 exactly, in **one pure engine**
     (`ever_one_platform_api::policy`) shared by the real service and the fake, so the two cannot drift (the
     conformance suite still checks outcomes, not the engine).
9. **`501 not_implemented`** joins the PS §3.4 table: *the installation's backend for the chosen target does not
   implement this operation yet* (`retryable: false`, with `backend` and `target_id`). It differs from
   `unsupported` (the backend can never do it, e.g. an in-place restore on Hetzner). Real-service operations
   that would reach a backend answer it after every check that precedes the backend call has passed, in PS
   order: authentication → caller registration → body validation (`422`) → idempotency → tenant exists (`404`)
   → tenant quota (`429 {scope: tenant}`) → installation cap (`429 {scope: global}`) → target policy (`422
   policy_denied {reason}`) → the backend (`501 not_implemented`). So quota and policy are enforced before any
   backend exists (AT-16, AT-24).
10. **What answers each route.** Every route of PS §2A.3 and IG §3.2 is in the OpenAPI documents and routed;
    none is silently missing.

    | Route group | Real service | Fake |
    |---|---|---|
    | tenants: quota, target policy (tenant, client), targets list | Postgres (this spec) | in memory |
    | `GET /v1/capacity` | policy and quota evaluation; per-candidate `capacity` and `est_cost_eur_hour` are `null` where the backend cannot report them (decision 11) | in memory |
    | machines, batches, lifecycle verbs, identity, jobs, events, images, cost report and cost statements | the provisioner and its backends (specs 015 and 018). A Kubernetes target does not create or hibernate machines, and egress updates do not reach the instance agent: both answer `501 not_implemented` | full lifecycle; cost statements unsigned (`signature: "fake"`) |
    | exports and wipes | spec 019; `501 not_implemented` when the installation has no archive store (or no secrets backend for the archive keys), or none serves the target's residency | full, verification always passes |
    | `GET /v1/runtime-releases` | `agent-runtime.releases` | configurable |
    | tenant-owned targets (`PUT …/targets/{id}`, `:verify`, `:drain`, `:disable`) | `501 not_implemented`: there is no custody for a tenant's credentials | in memory, `:verify` always passes |
    | Inference: tenant / client / group policy | Postgres, versioned, audited (this spec) | in memory |
    | Inference: health, usage, events, instance registration, deregistration, activity, budget override, statements, kill switches | spec 017 | in memory |
    | Inference: capture | `501 not_implemented`: the gateway stores no prompt or response body | in memory |

11. **Capacity before backends exist.** `GET /v1/capacity` returns the policy's candidate list in PS §2C order with
    `capacity` and `est_cost_eur_hour` nullable: a target with a `rate_card` cost model gets its price from the
    card (pure arithmetic, PS §2C), a `provider_pricing` target gets `null` until its backend implements
    `price()`, a `tenant_paid` target `0`. `chosen_target_id` is the first candidate not known to be full whose
    price is known and inside the cost ceiling; **a target whose price is unknown is never chosen under a cost
    ceiling** (conservative: PS §2C step 5 needs the estimate).
12. **Idempotency** (PS §2A.2): every mutating request needs `Idempotency-Key` (1–64 printable ASCII, compared
    byte for byte); `(caller, key) → request hash, status, response` is kept 30 days; the same key with the same
    method, path and body replays the stored response, a different body answers `409 idempotency_mismatch`.
    Only non-retryable outcomes are stored, so a retry after `429 rate_limited` or `503` can still succeed. The
    request hash covers the write-only enrollment token; the token itself is never stored, logged or returned.
13. **Errors are one shape** (PS §2A.1, §3.4): `application/problem+json` with `type`, `title`, `status`,
    `detail`, `code`, `retryable` and, where listed, `scope`, `reason`, `pjob_id`, `backend`, `target_id`.
    The table of codes lives once, in `ever_one_platform_api::problem`, and a test checks it against PS §3.4.
14. **Identifiers.** `tenant_id`, `client_id`, `instance_id`, `group_id` are the caller's opaque ids
    (`[A-Za-z0-9._-]{1,64}`), so both Ever Ops' UUIDv7 and the `ins_<ULID>` form of PS §1 pass;
    Ever One mints `mch_<ULID>`, `pjob_<ULID>`, `bat_<ULID>`, `exp_<ULID>`. Label keys `[a-z0-9_-]{1,40}`, at
    most 8, values `[A-Za-z0-9._-]{0,63}` or null.
15. **Targets carry `regions[]`** (additive to PS §2C `TargetView`): the location groups of PS §8.6 the target
    serves, which `TargetPolicy.regions` filters on.
16. **Versioning** (PS §2A.1, IG §3.2): `/v1` and `/control/v1`; additive changes only within a version; a
    breaking change ships as `/v2` served beside `/v1` for ≥ 90 days. Each document states its version
    (`1.0.0` as this spec defines it; later specs add to it), and a test fails when the checked-in document differs
    from the code.
17. **The OpenAPI documents are generated from the contract crates and checked in as JSON**:
    `crates/contracts/platform-api/openapi/provisioner-v1.json` and `inference-control-v1.json`,
    `crates/contracts/instance-proto/openapi/runtime-v1.json` and `frames-v1.json` (the frame catalogue). PS A1
    names `crates/plugins/provisioner/openapi.yaml`; the document lives with the types instead so that the
    service, the fake and the client share one source, and JSON avoids a YAML serializer dependency. The
    platform listener serves them at `GET /v1/openapi.json` and `GET /control/v1/openapi.json`;
    `ever-one platform openapi --api provisioner|inference|runtime|frames` prints them.

### 2.3 Clients, the fake and the suite

18. **`ever-one-platform-client`** is a typed `reqwest` client (rustls, no OpenSSL) with one method per route of
    the two APIs, a per-consumer mTLS identity (`ClientConfig::with_identity` + `with_ca`), automatic
    `Idempotency-Key`s (or the caller's own), and `ClientError::Problem` carrying the decoded problem. It is the
    crate Ever Ops' `platform-ever-one` plugin depends on. Crates are not published to crates.io (spec 001
    D19): Ever Ops pins a git tag of this repository (`platform-api-v1.0.0`).
19. **`platform-fake`** (`ever-one-platform-fake`) serves the same two APIs from memory for consumers' tests
    (quota errors, slow boots, events out of order): full machine lifecycle with a
    configurable boot delay, batches, exports with an always-passing verification, identity issuance (a fake
    instance CA signs the CSR, SAN `spiffe://one.ever.co/instance/<id>`), events with cursors and optional
    duplicate delivery (at-least-once), cost reports, inference policies, registrations, usage injected through
    `/_fake/*` control routes. **Caller identity in the fake comes from the `X-Ever-Fake-Caller` header** (no TLS),
    and the fake refuses a non-loopback bind unless `--allow-remote`: it is a test double, never a service.
    Embedded: `PlatformFake::spawn(config) -> FakeHandle { base_url }`; standalone: the `ever-one-platform-fake`
    binary.
20. **One conformance suite** (`ever-one-platform-conformance`), run through the client against a `Subjects`
    value (caller A, caller B, a caller registered with neither API, an anonymous client):
    - **core tier** — must pass everywhere: authentication (anonymous → 401), caller scoping, tenant creation and
      quota round trip, quota 0, target policy round trip and versioning, policy validation, target listing,
      capacity and policy denials (`backend_not_allowed`, `target_not_allowed`, `residency`, `region`,
      `isolation`, `cost_ceiling`), quota denials before policy, idempotency replay and mismatch, problem shape,
      **a second consumer isolated by tenant and quota**, inference tenant / client / group policy and their
      isolation;
    - **lifecycle tier** — machine create → read → stop/start → destroy rules (export-before-destroy, two
      approvals in prod), batches, events by cursor, identity issuance, exports, cost report, inference
      registration, usage and kill switches. An implementation may answer a lifecycle case with
      `501 not_implemented`; the suite then records the case as **skipped (not_implemented)**, never as passed.
    The fake must pass **every** case with no skip (its test asserts it). The real service must pass the core tier,
    and its skips must be a subset of a list in the test, which says why each case is skipped: tenant-owned
    targets (no custody for a tenant's credentials) and inference capture (the gateway stores no body). A new skip
    fails the build. The suite uses a shared
    fixture of platform targets (`fixture::platform_targets()`), configured into both the fake and the real
    service.
21. **`ever-one platform dev-ca`** writes a development CA, a server certificate (SANs `localhost`, `127.0.0.1`)
    and a client certificate per caller (`--callers ever-ops,conformance-b --env dev`) with `rcgen`; keys are
    written with owner-only permissions where the OS supports it. The certificates are for this machine: the
    command says so and production never uses them.

### 2.4 `instance-proto`

22. **Ever One owns the Runtime API; Ever Ops implements it.** `ever-one-instance-proto` is the only definition of
    `/v1/instance/*`: the routes and their bodies, the link handshake (`hello` / `welcome`), the frame envelope
    (`{v, id, seq, type, ts, payload}`, ≤ 1 MiB), **one frame catalogue** (`FRAMES`: type, direction, durable),
    the down frames (`task.assign`, `task.message`, `task.cancel`, `action.result`, `instance.command`,
    `config.update`), the up frames (`task.state`, `task.progress`, `action.request`, `question`,
    `diary.upsert`, `usage.batch`, `alert`, `health`, `session.event`), the control frames (`ack`, `uack`,
    `ping`, `pong`), the meter event `ever-tech.meter.v1` (IA §9.1, agreed with Ever Ops' metering spec §4) and the
    health frame (IA §10.1). A controller **may not add or change a field** (IA B1); Ever Ops' api-spec §7 and §8A
    point here and reference `frames-v1.json` instead of redefining frames.
23. **Enrollment** (IA §3.3): `POST https://ops-instance.ever.co/v1/instance/enroll` for Ever Ops (each controller
    publishes its own public enrollment base), public, no client certificate, the token in the body. Every
    failure answers **`401 {"error":"enrollment_refused","reason":<code>}`** with exactly the reason codes
    `token_invalid`, `binding_mismatch`, `image_mismatch`, `instance_state`, `identity_unavailable` (the same set
    for `:rejoin`); `429` with `Retry-After` for the rate limit. The response is signed (`Ever-Signature`,
    Ed25519 over the canonical JSON).
24. **Instance identity**: Ever One's Instance CA issues the certificates (Ever Ops' enroll handler calls
    `:issue-identity` and passes the material through), URI SAN **`spiffe://one.ever.co/instance/<id>`**, 7-day
    TTL, renewed at ⅔. `instance_proto::spiffe` parses it and accepts the legacy `spiffe://ever.tech/instance/<id>`
    **only through an explicit `accept_legacy` flag** for verifiers during the wire-level rename of decision 5; it never issues it.
25. **The bodies the program specs name but do not shape** — `/uploads`, `/github/token`, `/secrets/lease`,
    `/cert/renew` — are shaped here from IA §2.5, §3.4, §4.2 and §5.1 (e.g. `POST /v1/instance/uploads
    {kind, content_type, bytes, sha256, task_id?} → {upload_id, url, method, headers, expires_at}`), and
    `403 item_not_allowed` is the lease route's one refusal (IA §4.2).

### 2.5 Settled choices

| # | Topic | Choice |
|---|---|---|
| 1 | Where the platform specs live in this repository | `specs/ever-one-platform/`, described in its `README.md`, and not `docs/`, which is the public documentation site. |
| 2 | One image or one per deployable | One `ever-one` image; `ever-one-provisioner` and `ever-one-inference-gateway` are deployables of it (decision 5). |
| 3 | Where callers are registered | In plugin configuration: `provisioner.callers` and `inference-gateway.callers` (decision 7). |
| 4 | What an operation without a backend answers | `501 not_implemented`, a code added to PS §3.4, after quota and policy (decision 9). |
| 5 | Capacity and the cost ceiling without backend prices | The figures are nullable, and a target whose price is unknown is never chosen under a ceiling (decision 11). |
| 6 | Tenant-owned targets without custody for a tenant's credentials | `501` in the real service; the fake implements them (decision 10). |
| 7 | How Ever Ops fetches the client crate, which is not on crates.io (spec 001 D19) | A git tag of `ever-co/one` (decision 18). |
| 8 | Format and place of the OpenAPI documents | JSON, generated from the contract crates and checked in beside them (decision 17). |
| 9 | The human subject in the audit trail | The optional `X-Caller-Subject` header, at most 128 characters, opaque (decision 8). |
| 10 | Required labels per caller (PS §2B rule 1, "for Ever Ops, the engagement label") | `provisioner.callers.<caller>.required_labels`; `ever-ops` is registered with `["engagement"]` (decision 7). |
| 11 | The instance id format: `ins_<ULID>` (PS §1) or bare UUIDv7 (IA §3.3) | Opaque `[A-Za-z0-9._-]{1,64}`, so both pass; the caller chooses (decision 14). |

---

## 3. Plugin surface

| Plugin | Contracts it touches | Platform routes (decision 6) | Public routes | Schema |
|---|---|---|---|---|
| `provisioner` | `provisioner-api` (reads `ProvisionerBackends`), `platform-api`, audit | PS §2A.3: `/v1/tenants/…`, `/v1/capacity`, `/v1/machines…`, `/v1/batches…`, `/v1/exports…`, `/v1/instances/…`, `/v1/jobs/{id}`, `/v1/events`, `/v1/images`, `/v1/cost-report`, `/v1/openapi.json` | none | `p_provisioner` |
| `provisioner-k8s`, `-hetzner`, `-proxmox` | `provisioner-api` (register a backend) | none | none | none |
| `agent-runtime` | `platform-api` | `GET /v1/runtime-releases` | none | none |
| `inference-gateway` | `platform-api`, audit | IG §3.2: `/control/v1/…`, `/control/v1/openapi.json` | none | `p_inference_gateway` |

Permissions: none (no workspace member acts on these APIs; callers are services). Outbound hosts: each backend
declares its own (spec 015). The listener's `ONE_PLATFORM_*` variables are the server's.

---

## 4. Acceptance criteria

### 4.1 The plugins

| # | Criterion | Proof |
|---|---|---|
| A0-1 | The host loads the six plugins in a dev boot: `ever-one plugins` and `GET /v1/plugins` list them; with the backends enabled the provisioner logs the registered backends (`k8s [sandbox]`, `hetzner`, `proxmox`) | boot of the built binary |
| A0-2 | A backend without `enabled: true` registers nothing; with it, it registers with the right isolation modes; `provisioner-k8s` defaults to `runtime_class: gvisor`, `sandbox`, and refuses `default_isolation: vm` without `kubevirt` | unit tests in each backend crate |
| A0-3 | The `ProvisionError` → HTTP table equals PS §3.4 plus `not_implemented`; `retryable()` is exactly PS §3.4's set | `ever-one-provisioner-api` unit tests |
| A0-4 | No plugin depends on another; the server builds with every plugin feature off; the boot stays green with every Ever One platform plugin disabled | the tier check, the `--no-default-features` CI step, the e2e boot test |
| A0-5 | CI runs fmt, clippy (pedantic, `-D warnings`), the tier check, `cargo deny` and the tests of every new crate | `ci.yml` |

### 4.2 The platform API

| # | Criterion | Proof |
|---|---|---|
| A5-1 | Versioned OpenAPI documents for the Provisioner API v1, the Inference control API v1 and the Runtime API v1 (plus the frame catalogue) are checked in and current; tenants, quotas and target policy are resources with their own paths and schemas | golden tests in `platform-api` and `instance-proto` |
| A5-2 | The real service enforces caller mTLS: no certificate → 401; another environment → 401; an unregistered caller → 403; a certificate from another CA → handshake refused | `e2e::platform` tests (real listener, test CA) |
| A5-3 | **The same conformance suite** passes against the fake (every case, no skip) and against the real service on real Postgres (core tier; skips ⊆ the named list) | `platform-conformance` test against the fake; `e2e::platform::the_real_service_passes_the_conformance_suite` |
| A5-4 | **A second consumer is isolated by tenant and quota**: caller B's tenant with the same id as caller A's is a different tenant; B's quota 0 refuses B and never A; B cannot read A's tenants, machines or inference policies (404) | conformance core cases `isolation_*`, against both |
| A5-5 | Quota is enforced before policy and before any backend; policy denials carry the PS §3.4 reasons | conformance core cases `quota_*`, `policy_*` |
| A5-6 | One `instance-proto` frame catalogue: every frame type appears once with its direction and durability; every frame and route body round-trips; the enrollment error set is exactly IA §3.3's | `instance-proto` unit + golden tests |
| A5-7 | Instance SANs are `spiffe://one.ever.co/instance/<id>`; the legacy domain parses only with `accept_legacy`; caller SANs `spiffe://one.ever.co/caller/<caller>/<env>` | unit tests |
| A5-8 | The client crate builds against the fake and the real service with the same suite; the fake runs embedded and standalone | the two conformance runs; a smoke of the `ever-one-platform-fake` binary |
| A5-9 | Tenant, quota and policy rows are caller-scoped in Postgres and audited with the caller and subject | `e2e::platform::rows_are_caller_scoped_and_audited` |

---

## 5. Not in this spec

- Machine provisioning on a backend (specs 015 and 018), images (specs 015 and 020), the runtime binary and its
  adapters (spec 016), inference routing, tokens, budgets and kill-switch effects (spec 017), export verification
  (spec 019), event push to a caller's endpoint (spec 018).
- Not built: machines on a Kubernetes target, tenant-owned targets, a staff API for callers and policies.
- Deployment: manifests and dashboards, self-host bundles, and the tailnet source check, which is a deployment
  control.

---

## 6. Constitution check

| Principle | How this spec meets it |
|---|---|
| I. Everything is a plugin | six plugins, one feature each, no sibling edges; the backend seam is a contract with a fake (`platform-fake` for callers; the backends are tested against API doubles, spec 015) |
| II. Permissive licences | new third-party crates: `tokio-rustls`, `hyper-util` (already in the tree), `x509-parser` and `rcgen` (MIT/Apache-2.0); `cargo deny` gates them |
| III. Addresses, not content | the platform stores tenancy ids, quotas, policies and audit rows; no customer names (PS A17) |
| IV. Real-time | no screen here; events have a cursor API |
| V. Measured performance | no public route added |
| VI. Spec first, maintainer-approved | this spec and its plan define the contract that the code implements |
| VII. Done = spec + docs + tests | conformance suite, golden documents, e2e on real Postgres, docs in `specs/ever-one-platform/` |
| VIII. Self-hostable | the listener is optional configuration; `dev-ca` gives a self-hoster a working CA in one command |
| IX. One action layer | these are service-to-service contracts, not user actions; they are not exposed as assistant/MCP actions |
| XII. Honesty | the real service says `not_implemented` instead of pretending; each crate's documentation says what it does not do |
