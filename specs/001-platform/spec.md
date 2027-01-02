# Feature Specification: the Ever One platform

Ever One™ is the hosted platform for Ever Zero projects and for the applications that run beside them. It is open source
under Apache-2.0: a Rust backend and a SolidJS web app over PostgreSQL. Users sign in at `one-app.ever.co`; the API answers
at `one-api.ever.co`; the documentation is at `one-docs.ever.co` (`apps/docs`, out of scope here). Anyone can run the same
platform on their own servers.

**Companion documents**:
- [rules.md](rules.md): the **binding** rules (R1–R152) every feature keeps
- [plan.md](plan.md): the architecture
- [design.md](design.md): the design system

---

## 1. Context

[Ever Zero](https://github.com/ever-co/zero) is a framework. A project is a Git repository of facts and an `ever.yml`; the
`0` command line and its local dashboard `0 ui` run it on a developer's machine. Ever One is the hosted, multi-tenant
platform around that framework. It covers Git-backed workspaces and projects, a hosted agent console, deployments, logs,
secrets, domains, integrations, compute, billing and teams. The same data works in both places: cloning a project's
repository and running `0 ui` shows what Ever One shows.

Two properties shape the design:

1. **It is open and self-hostable.** The product path needs no proprietary service (constitution principle II), so anyone can
   run the whole platform.
2. **It is one stack.** Rust and SolidJS, everything a plugin, every page live, performance measured.

Specs 002 onwards specify each area in full; this one holds what they share. The hosting of any application on servers,
clusters and clouds starts at spec 022 ([overview](../hosting/README.md)).

## 2. Goal

- **The full capability set.** Every area in §4 is implemented for real. A provider that is not configured says so; nothing
  pretends to work (D13).
- **One stack.** Rust (axum, tokio, sqlx, Postgres) and SolidJS (Vite, shadcn-solid, Tailwind 4), with no React, Next.js or
  NestJS.
- **An embedded AI assistant** that can do what the UI can (D9).
- **Everything a plugin, every screen real-time.**
- **Self-hostable.** The whole platform runs with Docker Compose.

## 3. User Scenarios & Testing

Each user story can be tested on its own. P1 stories are the minimum for a usable platform, P2 stories complete it, and P3
adds the operator and agent surfaces.

### US1: Sign in without a third-party identity service (P1)

A developer opens `one-app.ever.co` and signs in with any of:
- a one-time email link
- GitHub, Google, LinkedIn or Facebook
- **Ever ID**, or any OpenID Connect issuer the operator configures (D2)

They land on their projects. No identity service is required, and there are no passwords.

**Independent test**: with only Postgres and a fake mail provider:
1. Sign up by email link, verify, and land on an empty projects page.
2. Sign out, then sign in again.
3. Revoke the session from another browser, and see the first browser signed out live.

**Acceptance scenarios**:
1. **Given** a new visitor, **When** they request an email link and open it within its TTL,
   **Then** an account and a personal workspace are created and they are signed in. The link works
   only once.
2. **Given** an account with a verified email, **When** they sign in with a social identity whose provider states that it
   verified the same email, **Then** that identity is linked to the existing account rather than creating a second one.
3. **Given** two active sessions, **When** one is revoked in Account → Sessions, **Then** the other
   tab is signed out within seconds (live), and its next API call returns 401.

### US2: Teams, members and roles (P1)

An owner creates a team, invites colleagues by email, and gives each one a base role (`owner`,
`admin`, `member`, `viewer`) or a custom role built from permission tokens. Users switch teams from
the header.

**Independent test**:
1. Invite someone and accept in another browser; the member list updates live for both.
2. Demote the member to viewer; their write buttons disappear and the API refuses their writes.

**Acceptance scenarios**:
1. **Given** an admin, **When** they invite an email, **Then** an invitation mail is sent, the
   pending invitation is listed, and it can be revoked or resent.
2. **Given** a custom role with `projects:read` only, **When** a member with that role tries to
   create a project through the UI or API, **Then** the UI hides the action and the API returns 403.
3. **Given** the last owner, **When** they try to leave or be demoted, **Then** the action is
   refused with a clear message.

### US3: Projects-first workspace backed by the user's Git (P1)

After sign-in the user lands on **Projects** for the active team. They can search, filter, switch
between grid and list, and create or import a project. A header switcher (default "All Projects")
scopes the sidebar to a single project.

Project and team facts live in the team's own `ever-workspace` registry repo and in each project's
data repo. The platform keeps only their addresses. Repos are created and written as the user
through the Ever GitHub App, with an OAuth fallback (D15).

**Independent test** (fake VCS provider):
1. Create a project; it appears live in a second tab.
2. Open it; the sidebar re-scopes to the project.
3. Rename it; the registry repo receives the change.

**Acceptance scenarios**:
1. **Given** a team with a connected registry repo, **When** a project is created, **Then** a
   registry entry is written to the repo and only its address is stored in Postgres.
2. **Given** a push to a project's data repo, **When** the GitHub App webhook arrives, **Then**:
   - its signature is verified;
   - it is classified as content or structural;
   - the user's site is **actually** revalidated or re-baked (D13).

   The reconciler heals any webhook that was missed.
3. **Given** a cancelled subscription, **Then** no Git repository is deleted, locked or withheld.

### US4: Embedded AI assistant (P1, D9)

A signed-in user opens the assistant panel, which sits between the sidebar and the content
(resizable and collapsible). They ask it to do things: "create a project from
my repo X", "invite ana@… as viewer", "show my failing deployments". The assistant calls the same
actions the UI calls, under the same permission checks, and shows what it did. A feature is reachable by chat on the day it
ships.

**Independent test**: with a fake model provider that returns scripted tool calls, the assistant
creates a project, and the projects page updates live. A viewer asking it to delete a project gets
a refusal, which comes from the action layer rather than the prompt.

### US5: Hosted agent console (P1)

From a project, the user opens **Console** and gets a live terminal running the **bare `0` agent
TUI** (D20), the same thing a developer gets by typing `0` locally, against that project. It runs on a durable runner, not in
a request handler:

| Runner | Where it is used |
|---|---|
| Kubernetes Job | Hosted default |
| Trigger.dev | Optional |
| Local process | Self-host default |
| Docker container | Self-host option |

All four are runner plugins (D4, D10). Users can detach, come back later, and see the scrollback.
Viewers can watch but not type. Other viewers' avatars are shown (D7).

**Independent test** (`runner-local`):
1. Open a console and type a command.
2. Close the tab, then reopen it; the scrollback replays.
3. Kill the session; it shows as ended in the list for every viewer, live.

**Acceptance scenarios**:
1. The relay validates every frame's shape and size and never interprets terminal payloads.
2. A runner publishes only with a session-scoped credential. A browser attaches only with a
   session that `authorize()` allows for that project. A session id alone grants nothing.
3. The v2 primitives work as [spec 008](../008-console-v2/spec.md) says: `/plan`, sub-agents, hooks, profiles, MCP
   slashes, `/rewind`, `0 init`, `0 memory`, `0 validate`.

### US6: Operational surfaces (P2)

Deployments, logs (stored, with live tail), secrets, domains (add an existing domain → verify →
attach), integrations and compute. Each works org-wide and per project, and each renders the Ever
Zero framework's surface views in SolidJS.

Secret values use the `secrets-ever` backend, which encrypts them in Postgres, by default. Other
backends are plugins: `secrets-openbao`, `secrets-github`, `secrets-doppler`, and the cloud secret managers of spec 030 (D5).

**Independent test**: for each surface, with fake providers, list items, act on them (promote or
rollback, set a secret by name, verify a domain), and watch the change appear live in a second tab.

### US7: Billing, credits, compute and webhooks (P2)

A team owner picks a plan, sets a spend cap, tops up credits, and connects their own cloud or
servers (BYO). Everything is billed by time only (D18): machine time; active
builder time at $0.10 per builder hour (no flat seat fee, viewers free, members unlimited); BYO
servers at $3/server/month and BYO cloud/Kubernetes at $3/node/month by the hour, with a
$10/cluster minimum; AI at cost.
Outgoing webhooks are configured per team, with signed deliveries, retries and a delivery log.
They run first-party, with an optional Svix provider (D6).

**Independent test**:
1. In Stripe test mode: start on Hobby → run metered minutes → upgrade the plan → hit the spend
   cap → paused → raise the cap → resume → cancel. All work and every published site stay intact.
2. A webhook endpoint receives a signed event that verifies with a stock Standard Webhooks library.
3. A builder's active minutes bill once per minute across two tabs; a viewer's never do.
4. A connected cloud pays by the node-hour with the $10 minimum, once per billing period.

### US8: Search, presence, flags and analytics (P2)

- Search and the command palette
- Live presence with avatars and cursors (D7)
- Feature flags
- Analytics written to the platform's own database
- The contact-sales form
- Cohort personalization for the **user sites Ever One serves** (rules §8), with identity claims request-scoped only. It is
  specified and not built: [spec 005 §3](../005-breadth/spec.md) says what it waits for.

### US9: Agents and operators (P3)

Every action is available over the REST API, MCP and the CLI as well as the UI and the assistant.
The staff tools (scoped grants + TOTP) show tenants, users, billing state and plugin health.

### Edge cases

- **The stream drops.** Every screen still renders, and live values show "as of {time}" until it
  reconnects.
- **A plugin is disabled at build time.** Its routes, nav entries, migrations and bytes are all
  absent, and the app boots green.
- **A provider plugin is not configured** (for example, no Stripe key). The dependent screen shows
  an honest "not configured" state and never crashes.
- **Two tabs act on the same entity.** Mutations are idempotent (idempotency key header), and the
  last committed state wins on every screen.
- **A GitHub App webhook arrives before the project registration commits.** The reconciler picks
  it up.
- **The assistant proposes a destructive action.** It asks the user to confirm in the UI before the
  action runs, and every action it takes is written to the audit log.

## 4. Requirements

### 4.1 Functional (by plugin)

- **FR-001 Identity.** Email magic link, plus pluggable identity providers:
  - GitHub, Google, LinkedIn and Facebook OAuth
  - Ever ID, and generic OIDC with a preset for `auth.ever.co`

  Accounts, linked identities, sessions (list and revoke), and API keys (scoped, hashed, shown
  once). No passwords. Passkeys and TOTP are optional second factors (spec 044).
- **FR-002 Tenancy.** Permission tokens and the viewer's meaning are in rule R25. Enterprise
  workspaces get per-workspace OIDC SSO with enforced sign-in (R24, spec 011).
  - Workspaces (teams), with a personal workspace for every account
  - Memberships
  - Base roles plus custom roles made of permission tokens, enforced everywhere
  - Invitations
  - Ownership-transfer rules
  - Audit log
- **FR-003 Projects.**
  - Git-backed registry: the team's `ever-workspace` repo plus one data repo per project
  - Create, import, rename and archive
  - Projects-first landing page
  - Org and project switcher
  - Project-scoped sidebar
- **FR-004 VCS.**
  - Ever GitHub App: app JWT, installation tokens, user-to-server tokens (stored encrypted), with
    an OAuth App fallback (D15)
  - Push-webhook verification
  - Content vs. structural classification
  - Real revalidate and re-bake of the site (D13)
  - Reconciler
- **FR-005 Console.**
  - Session records
  - A PTY relay with a fixed frame contract: frames
    `stdout`/`stdin`/`resize`/`exit`/`error`/`log`, a 1 MiB frame bound, and the v2 control
    channel
  - Offline backlog, scrollback replay and heartbeat
  - Governance, and authenticated, authorized attach
  - The v2 primitives (spec 008)
- **FR-006 Runners.** A `runner` contract with providers `runner-k8s` (hosted default),
  `runner-triggerdev`, `runner-local` (self-host default) and `runner-docker` (D4, D10).
- **FR-007 Surfaces.** A Solid renderer for the framework's `RenderedView` JSON IR, including the
  node kinds `nav`, `table`, `key-value`, `log-stream` and `metric`. Validation fails closed, and
  there are no iframes.
- **FR-008 Operational surfaces.** Deployments, logs (stored, queryable, with live tail), secrets
  (`secrets-ever` default, `secrets-openbao`, `secrets-github` and more), domains, integrations and
  execution backends (spec 003).
- **FR-009 Billing.** Implements **time-only billing (D18)**:
  - Plans: Hobby, Pro and Enterprise, with **no flat prices and no flat seat fees**: builders pay
    $0.10 per active hour (metered per minute, no cap; free on Hobby), viewers are free, members
    are unlimited. They differ by included minutes, the builder rate, BYO features, limits,
    support and SSO.
  - Metered machine time: Ever-hosted nodes per minute from the machine catalogue, hosting (D16),
    the console runner, and BYO as a per-server time fee; BYO cloud/Kubernetes at $3/node/month
    per node-hour, minimum $10/cluster/month.
  - AI passed through at cost, or BYOK. AI on Ever-hosted machines is machine time.
  - Spend caps (default $100, alert at 75%), pause behaviour, and a subscription/account state
    machine; builder time and the BYO charges count against the cap.
  - Stripe usage-based billing; webhooks are verified and idempotent.
  - **No percentage fees, markups or top-up fees.**
- **FR-010 Credits and compute.** A credits wallet with top-ups. Compute: managed and BYO servers,
  connected clouds (real connect flows per cloud provider plugin), cluster nodes and observed
  node-hours, billed as the BYO control-plane charge with a per-cluster minimum (D18, spec 013, R120).
- **FR-011 Outgoing webhooks.** First-party, with an optional `webhooks-svix` provider (D6):
  - endpoints per team, with event-type filters
  - Standard Webhooks signatures
  - retries with backoff, a delivery log, and replay
  - real events for projects, deployments, members, billing and the console
- **FR-012 Notifications.** An in-app inbox with a live bell and per-type preferences. Email goes
  out through the `mail` contract; other channels are plugins (spec 038). Notifications are sent for real events: invites,
  billing, deployment failures, console ended.
- **FR-013 Breadth.** Search, presence with cursors, feature flags, analytics and contact-sales (spec 005). Personalization
  is specified there and not built.
- **FR-014 Action layer.** Every action is exposed through the REST API (OpenAPI 3.1, generated), the assistant, MCP and the
  CLI. The action layer also serves what the framework's operational verbs need (`DeployTargetOps`, `EnvOps`,
  `ProjectBindingOps`), so the `0` CLI's hosted verbs work against Ever One:
  `login` (device grant), `link`, `pull`, `deploy`, `promote`, `rollback`, `env`, `logs`,
  `inspect`, `domains` and `alias` (R23, R108).
- **FR-015a Binding detail.** FR-003 to FR-013 are specified in full by [rules.md](rules.md):
  projects §4, watch §5, console §6, surfaces §7, personalization §8, framework contracts §8a,
  billing §3 and §8b, IA §8c, ops §8d. Each feature spec restates the rules of its area as acceptance criteria.
- **FR-015 Assistant.** A chat panel in the shell. Model access goes through the `model-gateway`
  contract, with OpenRouter as the provider. Tools come from the action registry, filtered
  by the user's permissions. Destructive actions need confirmation, and every action is audited.
- **FR-017 Hosting (D16, D17).** A `hosting` plugin serves each project's Ever Zero runtime:
  - **Where it runs:** Ever-hosted nodes and BYO compute.
  - **Hosts:** `one-<project>.ever.app` (production), `one-<project>-<ref>.ever.app` (previews) and the
    project's verified, attached custom domains, with automatic TLS.
  - **How it is reached:** it is the backend of the `ever` deploy target, and promote/rollback re-point the env alias (R76).
  - **Alongside it:** a deploy that the framework ships to another target is recorded in the same deployments
    surface (R77).
  - **Billing:** hosting is metered by time (D18), like every other compute.

### 4.2 Non-functional

- **NFR-001 Stack.** Rust 1.101 with axum, tokio and sqlx; SolidJS with Vite, shadcn-solid and
  Tailwind 4. No React, Next.js or NestJS in the product path.
- **NFR-002 Everything is a plugin.** Enforced by a tier check plus a zero-byte test for disabled
  plugins.
- **NFR-003 Real-time.** Every signed-in screen is live, over SSE or WebSocket on an outbox-fed,
  bounded hub. Every screen still works with the stream down.
- **NFR-004 Performance.**
  - Sign-in page: Lighthouse ≥ 0.98, target 1.00
  - Shell: a JS budget
  - API: p99 budgets measured against a seeded corpus
- **NFR-005 Security.**
  - Tokens are stored only as hashes.
  - Cookies are `HttpOnly`, with CSRF protection.
  - Every webhook signature is verified.
  - Secrets are never stored in plaintext, and GitHub user tokens are encrypted.
  - Auth endpoints are rate-limited.
  - CSP and security headers are set on every response.
  - Privileged actions and every assistant action are audit-logged.
- **NFR-006 Licences.** The repository is Apache-2.0. Dependencies are MIT/Apache-2.0 (plus the
  permissive family) only.
- **NFR-007 Self-host.** Docker Compose runs `ever-one` + Postgres, and every vendor is optional.
- **NFR-008 Observability.** `tracing` JSON logs, a Prometheus `/metrics` endpoint, and health and
  readiness probes. An OTLP exporter is optional.
- **NFR-009 Accessibility.** Every page passes axe with no violations, and the shell, console and
  assistant are fully keyboard-operable.
- **NFR-010 Theme.** Light by default, dark via `prefers-color-scheme` or a toggle, with no flash
  on load.
- **NFR-011 Packages (D11, D19).**
  - Frontend packages are named `@ever-one/*` and follow semver at `0.x`; their npm access is **restricted**.
  - Rust crates are versioned `ever-one-*`, and they are **not** published to crates.io: a
    dependant pins a git tag of this repository.

### 4.3 Plugin surface

Every product capability is a T4 plugin, with a TypeScript half where it has pages. The catalogue is in
[plan.md §3.2](plan.md). The core, which is not made of plugins, is:

- `core`, `plugin-api` and `contracts/*`
- `db`, `auth`, `tenancy`, `realtime`, `audit` and `plugin-host`
- the binaries

## 5. Out of scope

| Piece | Why it is not here |
|---|---|
| Product and marketing sites | They are not the platform. They link to its entry points (R12). |
| The documentation site | `apps/docs` builds `one-docs.ever.co` from `docs/`; it is not part of the platform runtime. |
| The Ever Zero framework | A separate product in `ever-co/zero`. Ever One consumes its contracts and never forks them. |
| Inference, shared node capacity, and observability and safety services | Each has, or will have, its own specification (D21). Plan §3.11 keeps the seams they need. |

## 6. Success criteria

- **SC-003** `just verify` is green: lint and the tier checks, Rust tests against real Postgres, TypeScript type checks and
  tests, and the web build. CI adds the licence and advisory gates, the bundle-size budget and the load test.
- **SC-004** `docker compose --profile app up` on a clean machine gives a working platform with local providers in
  under 5 minutes once the image is built.
- **SC-006** Every action is reachable through the UI, the assistant, the API, MCP and the CLI,
  checked automatically.

## 7. Decisions

Other specifications and the code cite these ids. Some numbers are not used.

| # | Topic | Decision |
|---|---|---|
| **D1** | Code shared with Ever Now | The money type, the ledger, the plugin host, the outbox and the real-time hub are shared with Ever Now, Ever's other Rust platform, so both keep one design for them. |
| **D2** | Login | **First-party Rust auth** (magic link plus GitHub, Google, LinkedIn and Facebook), and OpenID Connect as plugins: "Sign in with Ever ID" (`login-ever-id`) and any other issuer (`login-oidc`, whose preset is "Sign in with Rauthy"). |
| **D4** | Where consoles and jobs run | **Kubernetes by default on the hosted platform** (`runner-k8s`), and Trigger.dev as an option (`runner-triggerdev`). Other durable runners are providers of the same contract (spec 005 §3). |
| **D5** | Where secret values live | **Postgres by default:** `secrets-ever`, envelope-encrypted. `secrets-openbao`, `secrets-github` (write-only), `secrets-doppler` and the managers of spec 030 are options. |
| **D6** | Outgoing webhooks | **First-party** Standard Webhooks, plus an optional `webhooks-svix` provider plugin. |
| **D7** | Live presence | **Avatars and cursors**, over the platform's WebSocket (throttled and coalesced). |
| **D9** | AI assistant | **Embedded in the shell**, acting through the action layer as the person. |
| **D10** | Console runner for self-hosters | `runner-local` by default, and `runner-docker` as an option. |
| **D11** | Packages | Frontend packages are `@ever-one/*` and crates are `ever-one-*`, both semver at `0.x`. D19 says what is published where. |
| **D13** | Seams | **Every seam has a working implementation:** re-bake, logs, surfaces, BYO compute, webhook and notification events. A provider that is missing is shown as missing, never as a success. |
| **D15** | Acting on GitHub as the user | The Ever GitHub App (user-to-server and installation tokens) by default, plus an OAuth App fallback. |
| **D16** | Hosting of users' sites | A `hosting` plugin serves each project's Ever Zero runtime on Ever-hosted nodes **and** on the customer's BYO compute, with routing and TLS for attached domains. It is the backend of the `ever` deploy target. Deploys the framework ships elsewhere are recorded beside it. |
| **D17** | Default host for hosted sites | **`one-<project>.ever.app`** (one zone for every installation, shared with Ever Works' managed Apps: every One label starts with `one-`, which Ever Works never hands out; One's own dev and stage use `one-dev-<project>.ever.app` and `one-stage-<project>.ever.app` and refuse project names `www`, `dev`, `stage` and those starting `dev-` or `stage-`). Never `*.ever.co`: user code stays off the platform's registrable domain. `ever.app` is not on the Public Suffix List: until it is, browsers treat every site under it as one site for cookies. Previews get `one-<project>-<ref>.ever.app`. |
| **D18** | Billing model | **Time-only (rates in spec 013).** A charge that can logically be billed per unit of time is billed by time; there is no other charge. You pay for three kinds of time. **Machine time:** Ever-hosted nodes per minute from the machine catalogue, hosting and the runner. **Builder time:** $0.10 per active builder hour, metered per minute, with no monthly cap and no flat seat fee; members are unlimited on every plan, viewers (members whose role only reads, R25) are free, and builder time is free on Hobby (one builder). **Bring your own:** $3 per BYO server per month while it is under management; for a BYO cloud or Kubernetes cluster, $3 per node per month, metered per hour each node is under management (a 730-hour month, about $0.0041 per node-hour), with a minimum of $10 per cluster per month. Builder time and the BYO charges count against the spend cap (default $100, alert at 75%) like every other meter. AI is passed through **at cost**, or BYOK; AI that runs on Ever-hosted machines is billed as their machine time. There are no flat plan prices, percentage fees, markups or top-up fees: top-ups are credited at face value, with tax added where it applies. Stripe is the payment provider. Plans (Hobby / Pro / Enterprise) differ by included minutes, the builder rate, BYO features, limits, support and SSO; the numbers are in specs 004 and 013. |
| **D19** | Published packages | npm packages have *restricted* access. Crates are versioned and **not** published to crates.io: a dependant pins a git tag of this repository. |
| **D20** | What the hosted console runs | **The bare `0` agent TUI**, exactly as when a developer types `0` locally. The runner starts a separate `0 ui` for the framework dashboard surfaces. Op-mode jobs run as `kind: task`. |
| **D21** | Inference, shared node capacity, observability and safety services | **Each is specified on its own.** This spec keeps the seams they need (plan §3.11). |
