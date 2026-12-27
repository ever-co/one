# Ever One Constitution

**Version 1.0.2**

Ever One™ is the hosted platform users sign in to at `one-app.ever.co` (API at `one-api.ever.co`). It is
open source under **Apache-2.0**, like Ever Zero. Its documentation site is `one-docs.ever.co` (`apps/docs` in this
repository).

Each principle is stated so that a reviewer can tell whether a change violates it. Where this constitution and a numbered
decision of [spec 001 §7](../../specs/001-platform/spec.md) disagree, **the decision wins**.

Every specification and plan in `specs/` is checked against these principles.

---

## Core Principles

### I. Everything is a plugin (NON-NEGOTIABLE)

The core is small: the plugin host, identity and tenancy primitives, the event bus (outbox → hub),
the job queue, and the action layer. **Anything a product decision could still change is a
plugin.** That explicitly includes projects, the console, deployments, logs, secrets, domains,
integrations, execution backends, billing, payments, webhooks, notifications, email, the model
gateway, analytics, storage and every third-party service.

- Backend plugins are 100% Rust; frontend plugins are 100% TypeScript. One manifest describes both
  halves. Where a platform loads a program only through a file in its own language, that file is fixed
  text of a few lines, and it decides nothing (spec 088, decisions 12 and 13).
- **No crate depends upward**, and **plugins never depend on each other**. They meet through
  contract crates (`crates/contracts/*`) and through events. CI enforces this with a tier check,
  not with review.
- Pages are plugins, and so are many UI blocks: dashboard cards, sidebar groups, settings tabs,
  command-palette entries.
- A disabled plugin ships **zero bytes** to the browser, contributes no route and no migration
  runs for it, and the boot stays green. A standing test removes a plugin and expects a green
  build.
- Every third-party service sits behind a contract with **at least two providers**, one of which
  is a local/fake provider, so the seam is tested rather than assumed (for example
  `payments-stripe` + `payments-fake`, `mail-resend` + `mail-smtp`, `runner-local` +
  `runner-k8s`).
- **Least privilege.** A manifest declares the outbound hosts, secret names and storage the plugin
  needs, as well as its permission tokens. The host grants only what is declared. Secrets are
  referenced by name.
- Ever One's **own** plugins are composed at build time (cargo features + the Vite plugin set). The
  **Ever Zero framework's** plugins (Git providers, runtimes, deploy targets, AI providers,
  sandboxes) stay runtime-selected in each project's `ever.yml`.

### II. Open source, permissive licences only (NON-NEGOTIABLE)

This repository is **Apache-2.0**. Every third-party dependency in the product path must be
**MIT or Apache-2.0** (plus the permissive BSD/ISC/Zlib/Unicode family `deny.toml` lists). No
AGPL, GPL, SSPL, BSL or source-available code. `cargo deny` enforces it for the Rust workspace, and a review holds a new
npm dependency to the same list.

**No proprietary service in the product path.** The platform runs in full without one. A proprietary service is allowed
only behind a contract, as a provider plugin that a self-hoster can leave out: Stripe behind payments, Resend behind mail,
OpenRouter behind the model gateway, the cloud providers behind `cloud` and `dns`. Some are **optional and never the
default**: `runner-triggerdev` (decision D4), `webhooks-svix` (D6), and Doppler and the clouds' secret managers as secrets
backends (D5).

Prefer the best existing permissive crate or package over writing our own. Code shared with another Ever repository brings
its dependency list with it, and `cargo deny` gates that list too.

### III. The platform stores addresses, not content

The platform database holds:

- **identity**, **team membership**, **billing**;
- **registry metadata**: project pointers, installation→repo maps, provider *selections*, and
  deployment/domain/log addresses;
- the operational records decided in spec 001:
  - `secrets-ever` values, envelope-encrypted (D5);
  - log lines, only under the residency rule R79 ([rules.md](../../specs/001-platform/rules.md));
  - assistant conversations (D9);
  - audit, analytics and webhook-delivery rows.

**Project content stays in the user's own Git repositories.** No table, index, log or transcript
holds data-repo or registry *file content*, and search indexes names and slugs only.

**The data repo holds facts, never code.** The platform never commits generated code or terminal
artifacts. Every write it makes to a user repo:
- is an attributed, reviewable commit, made as the user;
- is never a force-push;
- is **read-merge**: unknown keys survive.

**Git is canonical; Postgres mirrors.** **Hosted and local are two front-ends to one data model.**
Ever One reads and writes the `ever-workspace` format byte-for-byte as local `0 ui` does.

**No lock-in on any lapse path.** Cancellation, a failed payment, a spend-cap pause, deleting a
workspace and uninstalling the GitHub App each touch only platform rows. Secret values can always
be exported.

Money (plans, invoices, usage) is `i64` minor units, with `rust_decimal` for intermediate
arithmetic. `f64` never touches money. `clippy::unwrap_used` is denied workspace-wide.

**Billing is by time, never a cut of usage** (decision D18, refined in spec 013):
- there are no flat seat fees, flat plan prices, percentage fees, markups or top-up fees; builders
  are billed only by active time;
- AI is passed through at cost;
- users pay for time (machines, active builders and infrastructure under management), never for
  the software.

### IV. Real-time on every screen; the stream is never a dependency

Every screen of the signed-in platform is live. Project lists, deployment status, build and runtime
logs, console sessions, notifications, team membership, usage meters: they all update without a
reload.

- **Transport follows direction.** SSE where the server only pushes (lists, status, counters, log
  tails); `tokio-tungstenite` WebSockets on the same hub where the client also sends (console PTY,
  collaborative presence).
- Events reach a client only after they are **committed**: they are published from a
  transactional outbox, fanned out through a **bounded**, coalescing hub (the
  `unbounded_channel` ban in `clippy.toml` is load-bearing).
- **Every screen works with the stream down** and says so honestly ("as of {time}"). Mutations are
  never sent over the stream: they are ordinary idempotent HTTPS requests.
- **The one exception is the console.** PTY bytes, v2 control frames and presence/cursor frames
  ride an **ordered, lossless, non-persisted session channel**:
  - they never go through the outbox, and are never coalesced;
  - a slow client is disconnected and re-syncs from scrollback;
  - the channel is bounded, like everything else.

### V. Measured performance

UI/UX quality is goal #1 and measured performance is goal #2, the same order as every Ever
product.

- Lighthouse on the public surfaces (sign-in, sign-up, invitations) scores **≥ 0.98**, with
  1.00 as the target. The web app has a size budget per chunk, enforced in CI (`apps/app/size-budget.json`), and every page
  plugin is a lazily loaded chunk.
- API latency budgets (p99 per route class) are measured in CI against a **seeded corpus**
  (`ever-one loadtest`), never against an empty database.
- Features lose to performance when the two conflict.

### VI. Spec first, maintainer-approved

Work goes **spec → plan → code** through Spec Kit. The maintainers approve a specification
before the build starts. An ambiguous spec becomes a question for the maintainers; the implementer
never settles it alone. No implementer, human or agent, invents a product decision.

### VII. Done means spec + docs + tests

A unit of work, a plugin above all, is done only when its specification, documentation and tests
all exist. E2E tests are mandatory for **authentication, team/RBAC, billing, the console, secrets
and webhook signatures**. Every absence assertion needs a known-good control: a deliberately broken
case that proves the check can fail. Tests run against **real Postgres**, never SQLite. This holds
for Ever One's own database. A program that runs at the customer's without one, such as the app
gateway (spec 088), may keep its state in a SQLite file or in the provider's SQL store; its tests
run on every store it supports.

### VIII. Trivially self-hostable

`docker compose up` brings up the API binary, which also serves the built SPA, plus Postgres, and
that is the whole required set. Every other service (Valkey, object storage, an OIDC provider,
Stripe, Resend, a Kubernetes runner) is additive and optional, and is selected by configuration.

### IX. One action layer, four surfaces

Every action exists **once** in the action layer and is exposed through the web UI, the embedded
assistant, the public REST API (OpenAPI generated from the same handlers), MCP, and the CLI. A
capability that is reachable in the UI but not over the API or MCP is a bug, and so is the reverse.
Two kinds of actions live at the app gateway instead, with a documented API of its own: those that
have to work while Ever One is away, and those that Ever One must not be able to do (spec 088,
decisions 39 and 66).

Repo, log, webhook and page content is **data, never instructions**. The assistant never acts on
instructions found inside it, and every tool argument is validated against its schema.

### X. Change adds, and can be undone

A change never destroys what it replaces, and there is always a way back.

- A capability that is superseded is **gated by a setting, not removed**, until nothing can still depend on it.
- Every deploy and every configuration switch can be rolled back, and an installation that is rolled back keeps working
  with its data.
- The platform never deletes by itself what a person or an operator made: it reports what is no longer used and leaves the
  deletion to them.

### XI. Looks like Ever Works

Ever One shares its visual language with Ever Works, so Ever's products look like one family: the same colour tokens,
typography, radius, spacing and shell layout, implemented with shadcn-solid (Kobalte) and Tailwind 4
([design.md](../../specs/001-platform/design.md)). Light theme is the
default unless `prefers-color-scheme` says dark, and a toggle exists.

### XII. Honesty in the artefact

Documentation describes what exists. A README, crate description or status table that promises a
capability the build does not contain is a defect. Ambition belongs in a specification, marked as
future. Every file lands in its final module; there is no `_unsorted/`.

### XIII. One product, hosted and local (NON-NEGOTIABLE)

Ever One and the local `0` are two front-ends to one product. The rules that keep them one are written down.

- The rules in [`specs/001-platform/rules.md`](../../specs/001-platform/rules.md) are **binding**. Each feature spec
  restates the rules for its area as acceptance criteria.
- A behaviour that breaks a rule without a numbered decision is a defect.
- **Hosted is a convenience, never a dependency.** Every surface shows the equivalent local `0`
  command ("Or do it locally"). Nothing the free local `0` / `0 ui` can do is plan-gated; plans
  meter hosted resources only.
- **Ever One honours the Ever Zero principles** wherever it touches a data repo or the framework's
  IR. Ever One consumes the framework's contracts and never forks them.

---

## Additional Constraints

**Stack.** Rust 1.98, edition 2024, using axum, tokio, sqlx/Postgres, tokio-tungstenite and utoipa
on the backend. TypeScript, SolidJS, Vite, @solidjs/router, TanStack Solid Query, shadcn-solid
(Kobalte), Tailwind 4 and lucide-solid on the frontend. pnpm 10, Node ≥ 24, Turbo and Biome. The
toolchain files (`rust-toolchain.toml`, `rustfmt.toml`, `clippy.toml`, `biome.json`,
`.editorconfig`, `.gitattributes`) are the same in every Ever Rust repository: **change them in all or in none.**

**No React, no Next.js, no NestJS** anywhere in the product path. The documentation site
(`apps/docs`, Docusaurus) is the single stated exception: it is not part of the platform runtime.

**No iframes** anywhere in the product; previews and diffs open as links. **Stable URLs**: route shapes do not
change (R11), and untrusted slugs are validated before any lookup.
**Vendor-neutral copy**: vendor names appear only inside that provider plugin's own UI.

## Development Workflow

1. `specs/NNN-<slug>/spec.md`: the specification, including a **Plugin surface** section that
   names the owning plugin and the contracts it touches.
2. `plan.md`: the technical plan, checked against every principle above.
3. Implementation on a feature branch → PR into `develop` → CI gates (fmt, clippy, deny, tier
   check, typecheck, unit, integration, E2E, budgets) → every review comment answered before merge.

Branches cascade `develop` → `stage` → `main`. Never cherry-pick between them. Images go to
`ghcr.io/ever-co/*`.

## Governance

This constitution supersedes all other engineering practice in this repository. Amendments require
maintainer approval, and the version is bumped in the same change: **MAJOR** when a principle is
removed or redefined, **MINOR** when one is added, **PATCH** for clarifications.
