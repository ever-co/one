# Architecture: the Ever One platform

**Spec**: [spec.md](spec.md) · **Rules**: [rules.md](rules.md) · **Design system**: [design.md](design.md) ·
**Principles**: [constitution](../../.specify/memory/constitution.md)

## Summary

Ever One is one Rust binary over PostgreSQL and one SolidJS web app. The backend is a Cargo workspace of tiered crates in
which nearly everything is a plugin. The frontend is a single-page app composed at build time from TypeScript plugin packages
and styled with one design system on shadcn-solid + Tailwind 4. Every screen is live: committed events flow through an outbox
to a bounded hub, which serves SSE; the console and presence use WebSockets. Every third-party service sits behind a contract,
as a plugin with a local alternative.

## 1. Technical context

| | |
|---|---|
| **Language / version** | Rust 1.101 (edition 2024, pinned in `rust-toolchain.toml`); TypeScript 5.9; Node ≥ 24; pnpm 9 |
| **Backend** | tokio, axum 0.8, tower-http, sqlx 0.9 (runtime queries + embedded migrations), utoipa 5 (OpenAPI), serde, thiserror, tracing, reqwest (rustls), `time`, `ulid` |
| **Frontend** | solid-js 1.9, @solidjs/router, @tanstack/solid-query 5, shadcn-solid on @kobalte/core, Tailwind 4 (`@tailwindcss/vite`), lucide-solid, Vite 8, vite-plugin-solid |
| **Terminal** | xterm.js (MIT) via `@xterm/xterm`, with the Solid wrapper written here, for the console |
| **Storage** | PostgreSQL 17. Optional: S3-compatible object storage |
| **Testing** | `cargo test` against real Postgres (the compose database); vitest + @solidjs/testing-library; axe-core; a size budget per chunk; a load test in the binary |
| **Target** | Linux containers, on Kubernetes or with Docker Compose |
| **Performance goals** | Sign-in page Lighthouse ≥ 0.98 (target 1.00); gzipped budgets per chunk (`apps/app/size-budget.json`); API p99 ≤ 50 ms for reads on a 10,000-project corpus (spec 007 decision 1); SSE fan-out bounded and coalesced |
| **Scale** | Multi-tenant: thousands of workspaces, each with tens of projects; long-lived console sessions |

## 2. How the design meets the constitution

| Principle | Where it holds |
|---|---|
| I. Everything is a plugin | §3: a small core; every product surface and every vendor is a T4 plugin. The tier check and the build with every default plugin off run in CI. |
| II. Permissive licences | `deny.toml`. No proprietary service is required. |
| III. Addresses, not content | The data model (§3.8) carries identity, tenancy, billing and registry addresses; secret values go through the `secrets` contract (D5). |
| IV. Real-time everywhere | `ever-one-realtime` (outbox → hub → SSE) is the only publish path; each plugin declares its topics. |
| V. Measured performance | The load test and the size budget run in CI. |
| VI. Spec first | Each feature has its `specs/NNN-*` before code. |
| VII. Done = spec + docs + tests | Unit tests in each crate, and the end-to-end suite in `crates/server/src/e2e.rs`. |
| VIII. Self-hostable | One `ever-one` binary (API + worker + static web app) + Postgres. |
| IX. One action layer | Actions are defined once in plugin crates as typed handlers, and served over HTTP, the assistant, MCP and the CLI from the same registry. |
| X. Change adds, and can be undone | Plugins are cargo features and configuration switches; migrations only move forward and keep older builds working. |
| XI. One visual language | [design.md](design.md), implemented in `packages/kit/*`. |
| XIII. One product, hosted and local | [rules.md](rules.md). |

## 3. Architecture

### 3.1 Repository layout

```text
crates/                       Rust workspace, tiered (the tier comments in Cargo.toml are the source of truth)
  core/ test-utils/ yaml/  T0    ids (ULID), errors (RFC 9457 problem), event envelope, money (i64 minor), port traits
  plugin-api/ http-api/    T1    the plugin trait, manifest, capabilities, registrar; how a plugin contributes routes and topics
  contracts/*              T1    one crate per swappable seam (§3.3)
  db/                      T2    Postgres pool, migrations (core + per-plugin schema p_<id>), outbox, job queue (FOR UPDATE SKIP LOCKED)
  auth/ oauth/             T2    accounts, sessions, magic link, OAuth/OIDC login, API keys
  tenancy/                 T2    workspaces (teams), memberships, base + custom roles, invitations, authorize()
  realtime/                T2    hub, topics, coalescing, dispatcher, SSE
  audit/ crypto/ ledger/   T2    the append-only audit log; sealing and HMAC; the double-entry ledger
  programs/                T2    durable programs: steps, leases, retries, deadlines (spec 023)
  registry/ watch/         T2    the ever-workspace format; the framework's decide()
  outbound/ oci/ s3/       T2    HTTP limited to declared hosts; the OCI and S3 clients
  k8s-apply/ k8s-render/ edge-caddy/   T2   the Kubernetes API client and renders; the edge proxy provider
  build-*/ probes/* discovery-scan/ adopted/ formats/ …   T2   building blocks of the node agent, builds and discovery
  runner-agent/            T2    the agent inside a runner: clone, PTY, relay, push-back (`ever-one runner`)
  instance-agent/          T2    `ever-instance-agent`, the agent of an agent machine (spec 016)
  platform-*/              T2    the platform API's typed client, fake and conformance suite (spec 014)
  plugin-host/             T3    registry, lifecycle, topological activation, config validation
  plugins/<id>/            T4    everything else (§3.2). No sibling edges, ever
  server/                  T5    the `ever-one` binary: `serve` (API + web app + real-time), `worker`, `migrate`, `openapi`, `plugins`, the operator CLI
  node/                    T5    the `ever-node` binary: the node agent without the platform (spec 025)
  integration-tests/ compute-conformance/   T6   cross-crate tests against real Postgres; one suite for every workload target
packages/                     pnpm workspace, named @ever-one/*
  kit/      tokens theme ui                                  the design system: no product logic
  runtime/  api-client realtime session plugin-host programs the web app's runtime
  sdk/      plugin-sdk                                       what a frontend plugin imports
  shell/    shell                                            sidebar, header, switchers, palette, regions
  plugins/  <id>/                                            frontend half of each plugin
apps/
  app/      the web app's composition root: picks the enabled plugins, builds with Vite
  docs/     one-docs.ever.co (Docusaurus), rendering docs/
deploy/     container images and examples
docs/       the documentation's content
specs/      specifications             .specify/ constitution + templates
tools/      the tier check, the advisory check, the sandboxes the CI suites use
```

Crates are named `ever-one-<name>` (`ever-one-core`, `ever-one-plugin-projects`, …) and packages `@ever-one/<name>`
(`@ever-one/ui`, `@ever-one/plugin-sdk`, …). Both are at 0.x semver (D11, D19).

A plugin id derives everything else:
- crate `ever-one-plugin-<id>`
- Postgres schema `p_<id>`
- cargo feature `plugin-<id>`
- API prefix `/v1/<id>`
- topic namespace `<id>:`
- frontend package `@ever-one/plugin-<id>`

### 3.2 Plugin catalogue

One manifest describes both halves of a plugin. `ever-one plugins` lists the plugins a build contains. The ids ending in
`-fake` are stand-ins for tests and offline development; they are opt-in.

**Identity, teams and the app**

| Plugin | What it provides | Specified in |
|---|---|---|
| `auth` | Sign-in: email links, identity providers, sessions, `/me` | this spec |
| `login-github`, `login-google`, `login-linkedin`, `login-facebook`, `login-ever-id`, `login-oidc`, `oidc-fake` | `identity-provider` implementations over one OAuth2/OIDC client (D2) | this spec, 011 |
| `account` | Profile, avatar, sessions, linked sign-ins, API keys, second factors, account deletion | this spec, 044 |
| `teams` | Teams, members, invitations, base and custom roles, groups, the audit log | this spec, 044 |
| `sso-oidc` | A team's own OpenID Connect provider, verified domains, enforcement | 011 |
| `ever-auth` | The framework's identity adapter for every `0` | 009 |
| `cli` | `0 login` (device grant) and the hosted settings `0` reads | this spec |
| `approvals` | Protected environments: approval rules and freezes | 044 |
| `notifications`, `notify-chat`, `notify-push`, `notify-paging`, `notify-fake` | The in-app inbox and bell, and notification channels | 038 |
| `mail`, `mail-smtp`, `mail-resend` | Delivery of queued mail, and its transports | this spec |
| `storage-fs`, `storage-s3` | Object storage (avatars, uploads, renders) | this spec |
| `search` | Cross-entity search (Postgres full-text) and the command palette's provider | 005 |
| `collaboration` | Presence: avatars and live cursors per page (D7) | 005 |
| `flags-db` | Feature flags in Postgres | 005 |
| `analytics-db` | Pseudonymous product events in Postgres | 005 |
| `contact` | The contact-sales form: a lead and an email | 005 |
| `admin` | Staff tools behind scopes and a TOTP step-up | 006 |
| `assistant`, `model-openrouter`, `model-fake` | The chat panel, and `model-gateway` implementations (D9) | 002 |
| `mcp` | The action registry as MCP tools | 006 |
| `hello` | The reference plugin: it proves both halves, and a disabled plugin's zero bytes | this spec |

**Projects, Git and the framework**

| Plugin | What it provides | Specified in |
|---|---|---|
| `projects` | The workspace registry (Git-backed, byte-compatible with `0 ui`), projects, the data-repo watch and its reconciler; provides `project-registry` (R1, R8, R9, R40–R45) | 002 |
| `vcs-github`, `vcs-gitlab`, `vcs-fake` | `vcs` implementations: repositories as the person, sealed tokens, push webhooks (D15, R50–R57) | 002, 005 |
| `sources`, `vcs-git`, `vcs-gitea`, `vcs-bitbucket` | Git connections and resource bindings, and more Git hosts | 029 |
| `console` | The hosted console: sessions, the relay, scrollback, v2 primitives, push-back (R60–R68) | 003, 008 |
| `runner-k8s`, `runner-triggerdev`, `runner-local`, `runner-docker` | `runner` implementations (D4, D10) | 003 |
| `tasks` | Run-to-completion work on runners: builds, logs, artifacts | 003 |
| `integrations` | Framework plugins, through the framework's own plugin admin (R83, R103) | 003 |
| `surfaces` | The framework's dashboard views, validated fail-closed (R70–R73, R101) | 003 |
| `renderer-zero` | Applies the watch's decisions: revalidate or re-bake (R51, R100) | 003 |
| `hosting`, `hosting-local` | Serving a project's Ever Zero runtime, on Kubernetes or on this machine (D16, D17, §3.10) | 003 |
| `domains`, `dns-doh`, `dns-cloudflare`, `dns-digitalocean`, `dns-hetzner`, `dns-route53`, `dns-fake` | Domains (add, verify, attach), the resolver, and automatic DNS | 003, 027 |
| `logs`, `drain-http`, `drain-otlp`, `drain-syslog`, `drain-fake` | Stored, queryable, live logs, and log drains (R78, R79) | 003, 037 |
| `secrets`, `secrets-ever`, `secrets-openbao`, `secrets-github`, `secrets-doppler`, `secrets-aws`, `secrets-gcp`, `secrets-azure`, `secrets-infisical` | Secret names, selection and export, and the backends that hold values (D5, R80, R81) | 003, 030 |

**Commerce and compute**

| Plugin | What it provides | Specified in |
|---|---|---|
| `billing` | Plans, metered usage, the spend cap, prepaid credit, the billing gates (D18) | 004, 013 |
| `payments-stripe`, `payments-fake` | `payments` implementations | 004 |
| `webhooks`, `webhooks-svix` | Signed outgoing webhooks per team, and an optional sender (D6) | 004 |
| `compute`, `cloud-digitalocean` | Runner and sandbox selection; managed and BYO servers; connected clouds | 003, 004, 025, 048 |
| `provisioner`, `provisioner-k8s`, `provisioner-hetzner`, `provisioner-proxmox` | The Provisioner API and its backends: agent machines | 014, 015, 018 |
| `agent-runtime` | The agent runtime's release channel | 016 |
| `inference-gateway` | The inference API for agent machines | 017 |

**Hosting any application**

| Plugin | What it provides | Specified in |
|---|---|---|
| `resources` | Environments, resources, releases and labels | 022 |
| `apps` | App manifests, the catalogue and the render | 021, 022 |
| `deployments`, `deploy-fake` | Deployments, rollouts, environment pointers, promote and rollback (R75–R77, R107) | 003, 031 |
| `deploy-flow`, `preflight-fake` | From a Git repository to a running app in one flow | 083 |
| `previews` | Preview environments per pull request or branch | 033 |
| `builds`, `builder-node`, `builder-kubernetes`, `builder-fake` | The build program and its executors | 032 |
| `registry`, `registry-zot`, `registry-oci`, `registry-fake` | Image registries and their grants | 032 |
| `target-node`, `kubernetes` | Workload targets: servers with the node agent, and attached clusters | 026, 028 |
| `volumes` | Persistent volumes, snapshots and moves | 034 |
| `databases`, `db-postgres`, `db-fake` | Managed databases and their engine drivers | 035 |
| `backups`, `backup-fs`, `backup-s3`, `backup-fake` | Backups and restore, and their destinations | 036 |
| `observe`, `metrics-prom`, `metrics-fake` | Metrics, dashboards, alerts, uptime and events | 037 |
| `jobs` | One-off and scheduled commands in a resource's image | 040 |
| `discovery`, `discovery-node`, `discovery-fake` | What already runs on a server, and adopting it in place | 080 |
| `accounts`, `account-fake` | Connected accounts and importers | 081 |
| `flows`, `flow-steps-core`, `flow-steps-fake` | Operations workflows | 082 |

### 3.3 Contracts (T1): the swappable seams

Each contract is a crate under `crates/contracts/`:

- **Identity and messages:** `identity-provider`, `mail`, `notify`, `webhooks`, `staff`.
- **Projects and the framework:** `vcs`, `project-registry`, `runner` (durable execution and job identity), `secrets`, `dns`,
  `deploy`, `logs`, `model-gateway`, `storage`.
- **Commerce and product:** `payments`, `billing`, `analytics`, `flags`, `licences`.
- **Compute and hosting:** `cloud`, `provisioner`, `platform-api`, `instance-proto`, `workspace-export`, `node-proto`,
  `resources`, `build`, `image-registry`, `edge`, `database-engine`, `backup`, `metrics`, `preflight`.
- **Discovery and operations:** `discovery`, `account`, `importer`, `flow`, `schedule`.

Plugins never depend on each other (constitution I); they meet through these crates. A contract defines a trait and a registry
that provider plugins fill, or a slot that one plugin fills and others read:
- `project-registry`, filled by `projects`: project lookup, registry reads, read-merge writes (R70, R8);
- `deploy`: deploy targets, the reports they send, the billing gate, and the runtimes `surfaces` reads views through;
- `logs`: the sink that runtimes and builds write through.

The `runner` contract mirrors the framework's `DurableExecutionProvider` one-to-one (R102), and the `logs` DTOs are the
framework's `LogEntry` (R106).

Each contract crate holds only traits, DTOs and error types and depends on T0 and T1 crates alone. Contracts with several
providers ship a conformance suite that every provider runs; running it on two providers is what makes the seam real.

### 3.4 Runtime topology

```text
browser ──HTTPS──► ever-one serve ─┬─ /            static web app (hashed assets, immutable cache)
   ▲                              ├─ /v1/*        REST (axum, OpenAPI via utoipa) ─► action layer ─► Postgres (domain + outbox, 1 tx)
   │                              ├─ /rt/sse      SSE (topic-scoped, auth-checked per topic)
   └────────── live ──────────────┴─ /rt/console/<id>, /rt/presence   WebSocket (terminal, presence)
                                         ▲
ever-one worker ── outbox consumers and schedules; job queue (SKIP LOCKED): mail, webhooks, reconcilers, metering, runner jobs
runner (Kubernetes Job | Trigger.dev | local process | container) ── ever-one runner ──WS──► /rt/console/<id> (session-scoped token)
```

`one-api.ever.co` and `one-app.ever.co` are served by the **same** binary. The web app calls `/v1` on its own
origin, so no CORS or third-party cookies are involved. The API host exposes the same routes for
API-key clients, and it also takes inbound webhooks (Stripe, Git hosts).
`serve` and `worker` are two processes from one image. For a self-hoster,
`serve --with-worker` runs both in one process.

### 3.5 Frontend plugin composition

- Each frontend plugin package default-exports a `definePlugin({ id, routes, nav, … })`
  manifest whose route components are `lazy()` imports.
- `apps/app` reads `one.plugins.json` (the enabled set, kept in step with the backend's cargo features)
  and a Vite plugin generates a virtual module that imports **only** enabled plugin manifests.
  A disabled plugin is never imported, so it ships zero bytes.
- The shell exposes named **regions** (sidebar groups and sections, scope switchers, header actions, account-menu entries,
  project and overview cards, resource tabs, command-palette providers) that plugins fill. Plugins never
  import each other; they import `@ever-one/plugin-sdk`.
- Data: TanStack Solid Query for HTTP. `@ever-one/realtime` keeps one SSE connection per tab,
  multiplexes topics, and refreshes query caches. It reconnects with backoff and marks
  data "as of {time}" while disconnected.

### 3.6 Identity and tenancy (core, not plugins)

- **Accounts** with verified emails. An identity joins an account by email only when its provider states that it verified the
  address. No passwords. **Login methods**:
  - email magic link
  - pluggable identity providers: GitHub, Google, LinkedIn, Facebook, Ever ID, and generic OIDC (D2)
- **Sessions**: 256-bit random tokens, stored only as SHA-256 hashes, `HttpOnly; Secure;
  SameSite=Lax` cookies, revocable, listed in account settings. CSRF uses a double-submit token on
  mutating cookie-auth requests.
- **API keys**: hashed and prefix-identified, with workspace scope and permission scopes. The key is
  shown once. Used by the CLI, by CI, and by the `0` framework.
- **`0 login`**: the OAuth device grant (RFC 8628), which mints a workspace-scoped
  API key (R23).
- **Enterprise SSO**: per-workspace OIDC with enforced sign-in (R24, spec 011).
- **Framework identity**: Ever One supplies the framework `EverAuthAdapter` (current user + GitHub
  token) to every `0` / `0 ui` it runs (R21, R109, spec 009).
- **GitHub tokens** are encrypted at rest, refreshed, and used with least privilege per operation.
  They never reach a repo, bundle, log or outbox row (R22).
- **Workspaces** (teams): every account has a personal workspace. Memberships
  carry a base role (`owner | admin | member | viewer`) or a tenant custom role with permission
  tokens, enforced on every action. Spec 044 adds role bindings on projects, environments and resources.
- **Authorization**: one `authorize(principal, workspace, permission)` evaluator in `tenancy`. Each
  plugin declares its permission tokens in its manifest. The UI hides an action whose permission
  the user lacks, and the API refuses it regardless.

### 3.7 Real-time design (`crates/realtime`)

- Every domain change writes an outbox row **in the same transaction**. Every `serve` process listens for committed rows and
  publishes a redacted public projection to its own hub, so any number of replicas serve live screens; the worker runs the
  durable consumers.
  The hub has bounded per-subscriber channels (`unbounded_channel` is lint-banned) and per-topic
  coalescing (latest-state wins inside a window).
- Topics are tenant-scoped (`projects:<workspace>`, `logs:<workspace>:<project>`, `tasks:<workspace>`, an account's own
  topic). Subscribing checks the same `authorize()` as the HTTP read.
- **Console exception (R61, constitution IV).** PTY bytes, v2 control frames and
  presence/cursor frames use a **separate session channel**: ordered, lossless and non-persisted.
  They never touch the outbox and are never coalesced.
  - Per session, the relay keeps bounded scrollback (64 KiB by default) in memory (R62).
  - A slow client is disconnected and re-syncs from scrollback.
  - The relay lives in the serving process. With several `serve` replicas, route `/rt/console/<id>` with consistent hashing on
    the path, so that a session's browsers and its runner meet on one process.
  - Runners dial the address the console's `relay_url` setting names, which can be an internal one (R141).

### 3.8 Data model

- **Core tables** (`one_*`): accounts, emails, login tokens, sessions, identities, API keys, workspaces, memberships, roles and
  role bindings, groups, invitations, the audit log, the outbox, jobs, rate limits, and durable programs; the `ledger_*`
  tables hold money.
- **Plugin schemas** (`p_<id>`) belong to their plugin; its migrations create them. With `ONE_DB_ROLES` each schema has its own
  database role (spec 010).
- **Foreign keys are real.**
- [residency.txt](residency.txt) lists every stored column and its type. A test compares it with the database (R143), so a new
  column is reviewed for what it stores.

### 3.9 The assistant (D9)

- The shell has three zones: sidebar → **assistant panel** (resizable,
  collapsible, open state remembered) → content. The panel appears only for signed-in users.
- **Tools are actions.** Every action in the action registry carries a JSON-schema input
  and a one-line description. The assistant sees only the actions `authorize()` permits for
  the current user and workspace. Actions marked destructive need a confirmation click in the UI
  before they execute.
- **Model calls go through the `model-gateway` contract.** OpenRouter is the provider, and
  the model is configured by the operator, not picked by the user. Turns run in the worker, and the panel follows them live.
- **Records are kept.** Conversations are stored per user (`p_assistant`), and what the assistant changes is
  written to the audit log with the assistant as the actor, on behalf of the user.
- **Live updates are automatic.** An action the assistant takes commits through the same outbox, so
  the content area updates live with no extra wiring.

### 3.10 Hosting user sites (D16, D17)

- **`hosting` plugin.** It runs each project's Ever Zero
  runtime (the `0` server: render tiers, two-layer cache, edge projection) as an immutable
  deployment: a Deployment per live environment on a Kubernetes cluster, in the namespace the operator configures, with a
  NetworkPolicy per site. `hosting-local` serves the same renders from one machine.
- **Hosts.** Production is `one-<project>.ever.app`, previews are `one-<project>-<ref>.ever.app`, and
  verified custom domains attach on top.
  - **Routing:** one Ingress per site host (`*.ever.app` reaches it through the Works cluster's ingress) plus per-domain host rules generated from
    attachments.
  - **TLS:** wildcard TLS for `*.ever.app` (at the edge on the hosted installation); a certificate per custom domain once
    it is verified (R82).
  - **Isolation:** `ever.app` is shared with Ever Works' managed Apps and is not on the Public Suffix List: until it is, browsers treat every site under it as one site for cookies.
- **Framework side.** `ever` is the deploy target that makes
  `0 deploy` ship to Ever One. Promote and rollback are alias re-points with no rebuild (R76).
- **Other targets.** A deploy that `0` ships to another of the framework's targets is recorded in the same `deployments`
  surface (R77).
- **Billing.** Hosting minutes are metered per environment (D18). A paused workspace keeps its
  published sites serving (R34).

### 3.11 Seams kept open

This spec does not build the services below, and it must not close the seams they need (D21):

| Service | Seam |
|---|---|
| An app catalogue | `projects` and `apps` are plugins, so a catalogue adds app entities with no core change; it uses the hosting plane (§3.10) |
| Private nodes | `compute` + the `cloud` contract + BYO servers and observed-hours metering |
| Shared node capacity | The runner agent and the `runner` contract are the starting point; scheduling other tenants' work and isolating untrusted hosts need a spec of their own |
| Payouts to third parties | Credit sits on the double-entry `ledger` with i64 minor units, so payee accounts fit it |
| Inference | `model-gateway` takes a serving provider and metering on the same contract (specs 017, 067) |
| Observability and safety services (evals, provenance, injection monitoring) | `logs`, its provenance fields, and the audit log |

## 4. Testing strategy

| Layer | Tooling | Gate |
|---|---|---|
| Rust unit | `cargo test` | every crate; `unwrap()` denied |
| Rust integration | `crates/integration-tests` against real Postgres | migrations apply, authorization denials, outbox rows, database roles |
| End to end | `crates/server/src/e2e.rs`: the assembled server over HTTP, with real Postgres and fake providers | sign-in, team/RBAC, projects, console attach/re-attach, hosting, billing, webhook signatures; again with a database role per plugin (spec 010) |
| Contract conformance | per-contract suites run against the providers | the seams of §3.3 |
| Architecture | `tools/check-crate-tiers.mjs`, and the build with every default plugin off | CI |
| Frontend unit | vitest + @solidjs/testing-library | each package |
| Accessibility | axe-core and a keyboard-only check over every routed page (spec 007 decision 4) | CI |
| Performance | `ever-one loadtest` on a seeded corpus (spec 007), the size budget per chunk | CI |
| Licences and advisories | `cargo deny`, `tools/npm-audit.mjs` | CI |
| Framework conformance | `decide()` vectors, the view kit's fixtures, the `ever-workspace` round-trip on a `0 ui`-authored fixture | pinned framework version, CI |
| Data residency | schema introspection against [residency.txt](residency.txt) | CI (R143) |
| No lock-in | E2E per lapse path: cancel, past_due, pause, workspace delete, App uninstall → repos untouched | CI (R4) |
| Live (credential-gated) | GitHub App, Stripe test mode, OpenRouter, the Kubernetes runner | nightly (R144) |

## 5. CI and images

- `.github/workflows/ci.yml`: fmt, clippy `-D warnings`, deny, the tier check, `cargo test`, the load test at 1/20 of the
  reference scale, the end-to-end suite with database roles, the sandboxes (node, edge, Kubernetes, S3), and the web checks
  (typecheck, lint, tests, build, size budget).
- `.github/workflows/k8s-build-one.yml`: builds `ghcr.io/ever-co/ever-one` (one image; `serve` and
  `worker` are commands) and pushes `:dev`, `:stage` and `:prod` by branch, plus `:sha-<sha>`.
- `.github/workflows/live.yml`: the credential-gated tier (R144), nightly and on demand.
- Frontend packages have restricted npm access. Crates are versioned and **not** published to crates.io (D19).
- **Webhooks bypass access gates.** `/v1/hooks/*` and the `/api/webhooks/{stripe,data-repo}` aliases
  verify their own signatures; a deployment behind an access gate exempts them (R140).
- `runner-triggerdev` deploys its task with Trigger.dev's own CLI, because deploying the platform does not
  redeploy Trigger.dev tasks.
