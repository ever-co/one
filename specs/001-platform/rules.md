# Rules: what every Ever One feature keeps (binding)

**Parent:** [spec 001](spec.md), whose §7 holds the numbered decisions (D1–D21).

This file is **binding**: every rule below holds in Ever One unless a numbered decision says otherwise, and that decision is
cited where it applies. Each feature spec (002 onwards) restates the rules for its area as acceptance criteria and links back
here. Other specifications and the code cite the rules by id (`R34`). Some numbers are not used.

**Shorthand.** "Zero 050" (or a bare "framework 050") is specification 050 of the Ever Zero framework, `docs/specs/050-*` in
`ever-co/zero`. §8a lists the ones used here. `0` is the framework's command line, and `0 ui` its local dashboard.

---

## 1. Product direction

| # | Rule |
|---|---|
| R1 | **Hosted and local are two front-ends to one data model.** Ever One reads and writes the `ever-workspace` registry and the data repos byte-for-byte as local `0 ui` does. Cloning a repo and running `0 ui` shows the same projects. A round-trip test on a `0 ui`-authored fixture proves it. |
| R2 | **Start with nothing installed.** Sign-in, create or import, and project work are all reachable in the browser. |
| R3 | **"Or do it locally"** is always present: every project view, every operational surface and the console show the equivalent `0` command for the same Git data. |
| R4 | **No lock-in on any lapse path.** Cancellation, failed payment (`past_due`), spend-cap pause, workspace deletion and GitHub App uninstall touch only platform rows. No repository is ever deleted, locked or withheld. There is an E2E test for each path. |
| R5 | **Hosted is a convenience, never a dependency.** Plans meter hosted resources by time (execution, hosting, nodes, active builder time, BYO servers and the BYO control plane; AI at cost; D18). Nothing the free local `0` / `0 ui` can do is plan-gated, and that includes the console's v2 primitives. |
| R6 | **The data repo holds facts, never code.** The platform never commits generated code or terminal artifacts. Every platform-written config is declarative YAML. |
| R7 | **Repo writes are reviewable and reversible.** Every write by the platform or the assistant to a user repo is an attributed commit (or PR), made as the user, and never a force-push. |
| R8 | **Read-merge writes.** Every write to `ever.yml`, `team.yml` or `projects/<slug>.yml` reads, deep-merges and commits. It preserves every existing and unknown key (including out-of-band keys such as `teach:init`) and keeps key order stable. Rebuilding an entry from form inputs is a defect; a test proves an out-of-band key survives. |
| R9 | **Git is canonical; Postgres mirrors addresses.** The registry repo is watched like a data repo. Pushes and the reconciler refresh the mirror, and the mirror never overrides Git. |
| R10 | **No iframes anywhere in the product.** Previews and diffs open as links. |
| R11 | **Stable URLs.** These route shapes do not change: `/`, `/sign-in`, `/sign-up`, `/projects/new`, `/projects/:id/…`, `/console/:projectSlug`, `/deployments`, `/logs`, `/domains`, `/team/secrets`, `/org/compute`, `/settings/{registry,compute}`, `/billing`, `/webhooks`, `/account`, `/search?q=`, `/contact?reason=`. One may redirect to the page that answers it. `/dashboard` and `/projects` redirect to `/`. Untrusted slugs are validated **before** any lookup and map to not-found. |
| R12 | **Entry points stay.** `/sign-in`, `/sign-up` and `/` are the targets that product sites link to. After sign-in the user continues to Projects, or to `/projects/new` when the link carries that intent. |
| R13 | **Data is never instructions.** Repo, log, webhook and page content is data; the assistant never follows instructions inside it. Tool arguments are schema-validated. |
| R14 | **Least privilege.** Each plugin manifest declares the outbound hosts, secret names and storage it needs, and the host grants only those. Secrets are referenced by name. |
| R15 | **Reproducible builds.** A re-bake reads only the repo and its declared secrets, never the platform DB. |
| R16 | **One source, every audience.** The framework's dashboard surfaces render the framework's own views (the Zero 048 IR); there is no parallel hand-built view of the same data. |
| R17 | **Framework plugins stay runtime-selected.** Ever One's *own* plugins are composed at build time. The *framework's* plugins (Git providers, runtimes, deploy targets, AI providers, sandboxes) are selected at runtime in `ever.yml`. |
| R18 | **Vendor-neutral copy.** Shell and surface copy names no vendor; vendor names appear only inside that provider plugin's own UI. |

## 2. Identity, onboarding, teams

| # | Rule |
|---|---|
| R20 | **First run:** account → personal team → GitHub connected (App install/authorize) → `ever-workspace` provisioned or connected → projects list with "New project". A user who signed in without GitHub (email, Google, LinkedIn, Facebook) is asked to connect GitHub before the registry is provisioned. A missing or revoked grant shows a reconnect screen. |
| R21 | Hosted identity satisfies the framework identity contract (`whoami`, `getGitHubToken`, role) used by `0 ui` surfaces and personalization (spec 009). There is one auth system per deployment. |
| R22 | GitHub tokens are encrypted at rest, refreshed, and used with least privilege per operation. They never appear in a repo, client bundle, log or outbox row (D2, D15). |
| R23 | **CLI login:** `0 login` uses the OAuth device grant (RFC 8628) against the platform's host and mints a workspace-scoped API key. `0 link --project <id>` binds to an existing project only. |
| R24 | **Enterprise SSO:** per-workspace OIDC with enforced sign-in, on the Enterprise plan (spec 011). |
| R25 | Permission tokens are `<plugin>:<verb>`. They include `billing:read` (every member), `billing:manage` (owner and admin by default), `projects:read`, `projects:create`, `projects:write`, `projects:manage`, `console:read`, `console:write` and `console:create`. Viewer = read-only: it can view the registry, surfaces and console output, but cannot mutate or type. |

## 3. Billing and metering (time-only, D18; see also §8b)

| # | Rule |
|---|---|
| R30 | **Seats are billed by active time (D18; spec 013).** Builders pay $0.10 per active builder hour on Pro and Enterprise, metered per minute from the app heartbeat (a visible tab with an interaction in the last 5 minutes). There is no monthly cap and no flat seat fee. A builder is a member whose role grants more than read; viewers and read-only custom roles are free. Members are unlimited. Hobby's one builder is free, and going over shows a warning but blocks nothing. A builder-minute counts once per team, billed to the session's active team. Builder time counts against the cap (R34). |
| R31 | A new workspace starts on **Hobby with no card**. There is no Pro trial: Pro has no flat price, and its builder and machine time are metered from the first minute. Only Enterprise has a trial (R121). |
| R32 | **Plan catalogue shape:** key, name, included minutes per meter, limits, feature map (SSO, BYO k8s, support), and Stripe price ids referenced by env name. Entitlements are **derived** from plan + status + live usage, never stored as fact, and `overAllowance` is reported per meter. Meters (all time-based, D18): `runner_seconds` (runner, console), hosting minutes per env, Ever-hosted node minutes, BYO server minutes, `builder_seconds` (active builder time) and `control_plane_cents` (the BYO cloud/Kubernetes control plane); AI cost passes through at cost. The catalogue also carries a per-plan builder rate and an advisory builder allowance (Hobby 1). |
| R33 | **Usage events** carry a unique id and are attributed to exactly one workspace and one period. They are de-duplicated and never dropped. Console runner time is metered as `runner_seconds`. Only `accepted` re-render events are metered. |
| R34 | **Spend cap:** alert at 75%; when projected spend crosses the cap, the workspace pauses. **Paused** means no new metered work (runner/console starts, AI calls, BYO metering, builder-time and BYO cloud metering), while reads, Git, published sites and local use keep working. Raising the cap resumes. Only `billing:manage` changes the cap. A separate trial-paused state (the Enterprise trial) keeps paid entitlements. The usage that crosses the limit is recorded, and then the workspace pauses; what goes over is at most one builder window, one node delta or one cluster minimum. |
| R35 | **`past_due`** keeps full access. Restrictions apply only once the subscription is `canceled` (R126), and then fall back to Hobby limits. The site stays up. |
| R36 | Duplicate, late or out-of-order Stripe events **converge by re-reading** the subscription from Stripe. A provider outage keeps the last synced plan and standing and never blocks work in progress (spec 007 decision 8). |
| R37 | A removed member's in-flight work stays billed to the team. Deleting a team with a live subscription terminates it with a final invoice and leaves Git untouched. Published sites stop only when the owner deletes them; repos are never touched. |

## 4. Projects and registry

| # | Rule |
|---|---|
| R40 | Registry files follow the `ever-workspace` format of the framework's strict reader **exactly** (`crates/registry`, spec 002 decision 1): `ever.yml`, `team.yml`, and `projects/<slug>.yml`. Strict, byte-stable round-trip; one project per data repo. |
| R41 | **Create:** the name becomes the repo name; visibility; seed (template or prompt); user or org owner. **Import:** seed the setup notes from a short README summary, never the README bytes. |
| R42 | Pointer status is one of `PROVISIONING`, `ACTIVE`, `DANGLING` or `ARCHIVED`. A dangling pointer is detected automatically (spec 007 decision 10) and shown honestly with a reconnect prompt. |
| R43 | **Typed errors:** `github-not-connected`; `name-collision` (rejected; slugs are de-duplicated); `registry-conflict` on a non-fast-forward push (never overwrite); `host-unsupported`. |
| R44 | **Delete** requires typing the slug and the owner or admin role. It removes platform rows only and never touches the data repo, billing, wallet or servers (servers are unassigned, not deleted). **Disconnect** is a soft archive. Repointing re-wires the watch and re-commits the registry. |
| R45 | Workspace defaults (render kit, deploy target, secrets backend, runner, sandbox) are tokens only and admin-gated. **Precedence everywhere: project → workspace → built-in default**, shown with its source. |

## 5. Data-repo watch

| # | Rule |
|---|---|
| R50 | Registering a project sets up the App watch. The user wires no webhook, hook URL or secret. |
| R51 | Classification is Zero 031's `decide()`, unchanged (R100). Content → revalidate; structural (`ever.yml`, kit, `.ever/` instructions and skills, a new route, a hot-set change) → re-bake; mixed → re-bake. |
| R52 | Invalidation is keyed off `dataVersion`: precise, with no blanket purge, and content edits never re-bake. `lastRenderedSha` advances only after acceptance. A repeated SHA is idempotent; the re-bake key is `rebake:<watch>:<sha>`; processing converges on the latest SHA. |
| R53 | **Webhook contract:** `X-GitHub-Event`, `X-Hub-Signature-256` (HMAC over the raw body) and `X-GitHub-Delivery`. Events: push, installation, installation_repositories, ping. Responses: 400 if unverifiable, 200 for ack or not-configured, 500 when dispatch fails (so GitHub retries). A verified but unmapped delivery → 200 + audit. Pushes to non-watched refs (default `refs/heads/main`) are ignored. |
| R54 | **Reconciler:** compares HEAD with `lastRenderedSha` using a precise `base..HEAD` compare (paths only), with a conservative structural fallback. Per-tenant failures are skipped. Runs every 15 minutes by default. |
| R55 | On App uninstall or revocation the watch becomes `SUSPENDED` or `UNINSTALLED`. Git is untouched and the user sees an honest state. |
| R56 | **Least-privilege App:** the watch reads contents and receives push events only. Writes happen as the user (user-to-server token, D15). |
| R57 | The App private key, webhook secret and re-bake token live in the secret store by name, never in a repo or a log. |

## 6. Console

| # | Rule |
|---|---|
| R60 | **Frames** are JSON text with base64 `data`: `stdout`, `exit{code,reason}`, `error{message}` and `log{entry,data}` from server to browser; `stdin` and `resize` (cols and rows ≤ 1000) from browser to server. The maximum frame size is 1 MiB. Unknown, malformed or non-string frames are ignored, and the relay never interprets payloads. Only `ws`/`wss` URLs are accepted. |
| R61 | **The PTY, v2 control and presence frames ride an ordered, lossless, non-persisted session channel.** They **never** go through the outbox and **never** pass through a coalescing hub. A slow client is disconnected and re-syncs from scrollback. |
| R62 | Scrollback (64 KiB) and the offline backlog (1,024 frames) are bounded and ephemeral: they live in memory or in the runner agent, never in Postgres or a repo. |
| R63 | Opening the console starts the project's live session or reuses it. It has five visible states: starting, attached, ended (completed, crashed or closed), cannot-connect, and refused. Refused is shown distinctly from cannot-connect. |
| R64 | **Push-back:** on session end or save, the runner commits the facts `0` changed (content and `.ever/`) as the user. It never pushes code or artifacts and never force-pushes. A push failure is non-fatal and shown to the user. |
| R65 | **The v2 primitives are governed on the server** (spec 008). Hooks are decided inside the job, and inbound hook decisions are rejected. The control envelope is strict, with a deep content-key denylist. Job ops are typed and content-free, with an idempotency key. The runner agent carries them to `0`. |
| R66 | The session state persists only an allowlist: the active profile name, checkpoint Git refs and worker ids. |
| R67 | The terminal supports selection, copy and find. |
| R68 | A spend-cap-paused workspace cannot start sessions, and sees a "paused" state (R34). |

## 7. Operational surfaces

| # | Rule |
|---|---|
| R70 | **One project resolver**, in the `project-registry` contract: the principal, the workspace and the slug. It validates the slug before any query. Outside the workspace → 404, with no existence leak. Inside the workspace but not permitted → 403. Nothing is read or streamed on refusal, and a blank workspace fails closed. |
| R71 | Every surface renders distinct, non-blank **ok, empty, 403, 404 and cannot-connect/not-configured** states. Refused is never shown as cannot-connect. |
| R72 | Framework views are validated against the **full** node union of the pinned `@ever-zero/plugin-ui` kit (22 kinds in kit 0.3, including `status-badge` and `connection-panel`), using conformance fixtures from the framework. A version mismatch, an unknown kind or an `iframe` node → cannot-connect, never a partial render. |
| R73 | Each view request carries a per-request **`ViewerScope`** for exactly one (project, route), derived from `authorize()`. It is never all-projects; a blank or unparseable scope is denied. Only a token-gated framework UI is used; a loopback-only one is refused. The framework token never reaches the browser. |
| R74 | Org-wide lists use **one** workspace-scoped, keyset-paginated query with a clamped page size, never one query per project. A test asserts that no foreign-workspace row is returned. |
| R75 | **Deployments:** the built-in environments are production, preview and development, with an env filter and a computed "current deployment" pointer per env; `ever.yml` may declare custom ones. Status (`queued`/`building`/`ready`/`error`/`canceled`/`unknown`) and URL readiness (provisioned, or pending + reason) are **separate** fields. The URL is shown only when known; terminal status is sticky; `building` is never invented; row id ≠ render id. |
| R76 | **Promote and rollback** re-point an env alias at an existing render with no rebuild, and show a "currently serving" banner and a "rolled back" badge. A target that cannot re-point gives a clear "unsupported", never a fake success. Both consult the billing gate. |
| R77 | **Deploy ingestion** writes exactly one address row per shipped deploy, attributed through the repo→project lookup. Unattributable events are dropped and logged, and rows hold no content, log body or token. |
| R78 | **Logs:** the `LogEntry` DTO is a superset that Zero 050's `LogEntry` can be assigned to (the render-trace fields plus level, source, deploymentId). The page, live tail and `0 logs --json` share it. Filters: level, source, deployment, since/until, with a clamped limit and a cursor. Rows show tier, cache outcome, degradation and provenance; an idle tail says "no live output". |
| R79 | **Log residency:** message bodies are persisted only when `ONE_LOGS_RETAIN_BODIES` is set **and** the source is request, build, runtime or system. `console` bytes are never persisted. Retention is a bounded rolling window. |
| R80 | **Secrets:** no API or UI returns a value after it is set. A list returns name, environment, readable flag and updatedAt; GitHub is write-only. Values have per-environment scope (production, preview, development, custom). Resolution order: project → binding → org default → `ever`, with the org default inherited at creation. Selection is written Git-first to `ever.yml` `secrets.provider` and mirrored in Postgres, and the team's secrets page flags divergence. Typed errors are `backend-unsupported` and `backend-token-unavailable`; there is no silent fallback, and a switch never copies values. |
| R81 | **Secrets reach runs and sites only as injected env**, limited to the names declared. Owners can always export `secrets-ever` values (`0 env pull --resolve`, or the API), including for a period after cancellation (no lock-in, R4). |
| R82 | **Domains:** states `PENDING`, `VERIFYING`, `VERIFIED`, `FAILED`. The challenge is a TXT record at `_ever-challenge.<name>` = `ever-verify=<token>` (or a CNAME). A domain is VERIFIED only on a real match, and a lookup failure (`verification-unavailable`) is distinct from no-match. Verify is idempotent and pollable. Names are lowercased; IPs, wildcards and public-suffix apexes are rejected; names are unique per workspace, and a verified name is unique across the installation. Only VERIFIED domains can be attached (unique per domain and project), and attachments are mirrored into the registry entry's `deploy.domains[]` via read-merge (a failed Git write defers the mirror). The platform **never writes the user's DNS** unless the workspace connects a DNS provider for it (spec 027). |
| R83 | **Integrations:** the installed list comes verbatim from the framework's plugin admin over the project repo (enabled/winning/degraded), grouped by category. Kinds: provider, extension, library, docs; library and docs plugins have no toggle. Enable or disable writes the right `ever.yml` key via read-merge; disable ≠ uninstall. Config forms are generated from `configSchema` and validated before write. Options holding secret values are rejected (env-name references only), and required secret names show bound/unbound with a hand-off to secrets. The catalog comes from `@ever-zero/catalog`; `deployerConfigurable:false` plugins are refused. Each write reports `requiresReboot`. |
| R84 | **Execution backends:** the server-sandbox selection writes `sandbox.provider` to `ever.yml` (default `node:vm`; commercial backends are never auto-selected). Runner selection is control-plane only. Console and re-bake jobs resolve the runner through the same effective-runner function. Status is honest (provisioned / selected-but-unprovisioned / local-default), an unprovisioned choice gives a typed error with no silent fall-through, and changes apply to new jobs only. |

## 8. Personalization

The personalization plugin is specified here and is not built; [spec 005 §3](../005-breadth/spec.md) says what it waits for.

| # | Rule |
|---|---|
| R90 | **Scope: renders of the hosted user sites**, not the Ever One app. A visitor to a deployer's site signs in with LinkedIn or Facebook, and the render is keyed by (route, visitor class), consuming Zero 032 unchanged. |
| R91 | Identity claims stay **request-scoped**: never in a shared cache key or value, another request, Postgres, logs or analytics. Anonymous visitors, crawlers and machine audiences (agent-md, agent-json, mcp) get the canonical render, and personalized renders exist only under `class:<id>`. RBAC roles never feed the cohort role. A test asserts that no personal data reaches the store or the cache. |
| R92 | The policy body lives in the deployer's Git and is validated against Zero 032's schema (`https://one-docs.ever.co/schemas/cohort-policy.json`). Postgres keeps only {repo, path, version, schemaId}. |
| R93 | Invalidate targets one cohort and never `shared`. It needs admin or `cache:invalidate`. Diagnostics contain no personal data. It returns 503 when no cache is provisioned. |
| R94 | Claims are treated as thin. Enrichment needs partner approval and is off by default. The one-tap role uses bounded buckets, the consent copy is honest, and cohorts are coarse so the cache hit rate stays high. |

## 8a. Ever Zero framework contracts (consumed, never forked)

Every path below is in `ever-co/zero`. A build pins one framework version, and the conformance vectors in this repository come
from that version.

The framework specifications cited in this repository, all under `docs/specs/` there:

| Number | Subject |
|---|---|
| 019 | The `0 ui` dashboard and its identity adapter |
| 027 | The agent's primitives: plans, sub-agents, hooks, profiles, checkpoints |
| 031 | Watching a data repo: `decide()` |
| 032 | Personalization cohorts |
| 034 | The CLI's operational verbs |
| 048 | Dashboard views as JSON |
| 049 | Deployments |
| 050 | Logs |
| 051 | Secrets providers |
| 052 | Domains |
| 053 | Plugin management |
| 054 | Server sandbox providers |
| 055 | Durable execution providers |

| # | Rule |
|---|---|
| R100 | **031 `decide()` is not forked.** Ever One runs the framework's pure `classify`/`decideAction`/`decide` (`packages/runtime/src/watch/decision.ts`) as a Rust port (`crates/watch`), and the port is allowed **only** behind a conformance suite generated from the framework's `decision.test.ts` vectors and pinned to a framework version. |
| R101 | **048:** render the **full** `NODE_KINDS` of the pinned `@ever-zero/plugin-ui` (`src/render/kit/catalog.ts`, including `action`, `console-mount`, `console-v2-panel`, `connection-panel` and `status-badge`). Check `ApiEnvelope {apiVersion:'v1', kitVersion}` before use, and reject any unknown kind. The API is GET-only. `action` nodes map to Ever One actions. Every `0 ui` Ever One runs gets an **`AuthorizationPort`** (`src/server/authorize.ts`) that can only *narrow* what the session grants. A null result or an exception denies. |
| R102 | **055:** the `runner` contract mirrors `DurableExecutionProvider` (`packages/core/src/durable/durable-execution.ts`) one-to-one. Job kinds are `console`, `rebake` and `task`, and each provider advertises its `kinds`. The handle is `{id, runner, ready, state, endedReason}`, and `ready` gates attach. A missing runner gives a typed error, never a silent fallback. Re-bake and op-mode jobs run as `kind: rebake` and `kind: task` on the selected runner. |
| R103 | **053:** list, enable, disable and configure framework plugins through the **shared `@ever-zero/plugin-admin` module** (`describe.ts`, `admin/provider.ts`), run by `0` in the runner. Ever One never keeps a second catalogue copy. Options go to `ever.yml` `plugins.<name>.options` and are validated against `configSchema`; only secret values go through `secrets`. |
| R104 | **051:** `secrets.provider` lives in `ever.yml` first. `SecretMeta` carries no values. `secrets-ever` values are resolvable *by name* by the runner, the hosted runtime and local `0 env`/`0 secret`, through a framework provider or as injected env. |
| R105 | **052:** attach writes `deploy.domains[]`, and `attachedDomainsOf` takes its union with the single-value `deploy.domain`, which must survive. |
| R106 | **050:** the `logs` DTOs are the framework's `LogEntry` (`RenderTrace` + `level`, `source`, `deploymentId`), provenance included. |
| R107 | **049:** lifecycle `queued\|building\|ready\|error\|canceled\|unknown`. The platform never fabricates a URL or a status. |
| R108 | **034:** the platform serves what `DeployTargetOps`, `EnvOps` and `ProjectBindingOps` (`docs/specs/034-cli-ops-verbs/contracts/ops-verbs.ts`) need, so that `0 login`, `link`, `pull`, `env`, `deploy`, `promote`, `rollback`, `logs`, `inspect`, `domains` and `alias` work against Ever One for hosted projects. Promote and rollback are immutable-render re-points. There are three built-in environments, plus a preview per data-repo branch. |
| R109 | **`EverAuthAdapter`** (`packages/plugins/ui/src/auth/contract.ts`), returning the current user and a GitHub token, is supplied to every `0` / `0 ui` Ever One runs, backed by D15 tokens (spec 009). |
| R110 | **AI cost seam:** console AI cost comes from the `agent.generate` span's `cost.usd`, which `0` exports over OTLP, because `0` calls its own provider. Assistant AI cost comes from the `model-gateway`. Both are billed **at cost** (D18), or not at all with BYOK (spec 007 decision 9). |
| R111 | **054:** `node:vm` is the locked default sandbox; commercial sandboxes are opt-in only. |

## 8b. Pricing and billing detail

Under D18 and spec 013, a charge that can logically be per time is billed by time: seats are active builder time, and the BYO
control plane is a per-node-hour charge with a $10/cluster minimum. There is no other charge: no flat plan price, no top-up
or AI percentage.

| # | Rule |
|---|---|
| R120 | **Tiers:** Hobby (free), Pro, Enterprise. **No flat plan prices and no flat seat fees.** Pro and Enterprise bill builders $0.10 per active hour; Hobby's one builder is free; viewers are free; members are unlimited. Pro adds BYO servers and clouds; Enterprise adds BYO Kubernetes and SSO. Included minutes are in spec 004. |
| R121 | **Enterprise trial-then-pause** (until sales resumes it) is a subscription state kept separate from the spend-cap pause. |
| R122 | **Included time:** each plan grants time every month (runner time: Hobby 3,600 s, Pro 100,000 s, Enterprise 5,000,000 s), which does not roll over. The paid wallet never expires. |
| R123 | **Ever-hosted nodes are priced per minute** from the machine catalogue (Micro to XXL; dedicated and ephemeral). BYO servers pay $3 per server per month, metered per online minute over a 730-hour month. BYO clouds (Pro+) and BYO Kubernetes (Enterprise) pay $3 per node per month, metered per hour each node is under management (~$0.0041/node-hour), with a $10 per cluster per month minimum. Per cluster and billing period the charge is `max(round(node-hours × 300 / 730), 1000)` cents. It is not prorated, and it applies at zero node-hours while the cluster is connected. A connected cloud account is one cluster. **No control-plane percentage and no markup** (D18). |
| R124 | **AI is billed at cost** (Ever-provided), or not at all with **BYOK**. No markup. AI that runs on Ever-hosted machines is billed as machine time. Billing refuses any AI rate other than 1:1. |
| R125 | **Top-ups are at face value, with no fee:** a $100 top-up is charged $100 plus tax where due (Stripe Tax), and $100 is granted. The platform's ledger is the record of prepaid credit under every payment provider; on a paid plan, the credit a closed period draws reaches the provider as an invoice credit (spec 004 decision 14). |
| R126 | **Dunning:** full access continues while `past_due`; restrictions apply only on `canceled`. |
| R127 | **Console attach is gated on an account in good standing and within its spend cap.** Scrollback replay, idle teardown and per-viewer handling are configurable. |

## 8c. IA and copy

| # | Rule |
|---|---|
| R130 | **Sidebar scope is derived from the URL alone** (no client state). Global `/console` is the "no project selected" view, and the switcher navigates to the project overview. |
| R131 | **No rationale that cites another vendor's product anywhere in repo files**: not in code, comments, commits or docs. A real integration is named where it is integrated. |
| R132 | **Naming:** never use a bare "Ever" as a product name. Write "Ever Zero", "Ever One", "Ever Now". |
| R133 | **Audit entries** record who, what, when and why, plus an undo reference wherever an inverse action exists. |

## 8d. Ops and hosts

| # | Rule |
|---|---|
| R140 | Incoming webhook paths (`/v1/hooks/*`, and the aliases `/api/webhooks/stripe` and `/api/webhooks/data-repo`) take no session: each verifies its own signature. A deployment that puts an access gate in front of the platform exempts them on every host. The paths do not change, so a provider's endpoint and its signing secret stay valid. |
| R141 | Runners reach the relay (`/rt/console/<id>`) through an internal address where there is one (the console's `relay_url` setting), not through a gated public host. |
| R143 | A **data-residency schema guard** introspects the database in CI against an allow-list of tables and columns ([residency.txt](residency.txt)). |
| R144 | **Live, credential-gated tests** are mandatory wherever a fake cannot faithfully exercise the path: the GitHub App, Stripe test mode, OpenRouter, the k8s runner (`crates/server/src/live.rs`, `.github/workflows/live.yml`). |

## 8e. Hosting user sites (D16, D17)

| # | Rule |
|---|---|
| R150 | `0 deploy` ships an immutable deployment to Ever One's managed runtime; `--prod` or Promote makes it live, and rollback re-points without rebuilding. Deploys to the framework's other targets are recorded beside it. |
| R151 | Hosted sites live on **`one-<project>.ever.app`** (previews: `one-<project>-<ref>.ever.app`), never on `*.ever.co`. `ever.app` is shared with Ever Works' managed Apps: every One label there starts with `one-` (the `hosting` and `domains` plugins refuse another prefix on it), and Ever Works never hands out `one` or `one-*`. One's own dev and stage use `one-dev-<project>.ever.app` and `one-stage-<project>.ever.app` and refuse the project names that would clash (`www`, `dev`, `stage`, `dev-*`, `stage-*`). `ever.app` is not on the Public Suffix List: until it is, browsers treat every site under it as one site for cookies. Verified custom domains attach on top with automatic TLS. |
| R152 | Published sites keep serving through a spend-cap pause and through `past_due` (R34, R35). Only the owner deleting them stops them. |

## 9. Wire contracts that stay compatible

| Contract | Where it is defined | What stays fixed |
|---|---|---|
| Console relay frames | `crates/plugins/console/src/relay.rs` | Frame kinds and directions, JSON + base64, 1 MiB, resize ≤ 1000 (R60) |
| v2 control channel and job ops | [spec 008](../008-console-v2/spec.md), `crates/plugins/console/src/v2.rs` | The envelope, its key denylist and one direction per kind (R65) |
| `ever-workspace` on-disk format | `crates/registry`, the framework's strict reader | Byte-stable (R1, R40) |
| GitHub App webhook | `POST /v1/hooks/github`, also served as `/api/webhooks/data-repo` | Headers, events and status semantics (R53) |
| Stripe webhook | `POST /v1/hooks/payments/stripe`, also served as `/api/webhooks/stripe` | Events, 400/200/500 semantics (R36) |
| Zero 031 | `crates/watch` | `decide()`, `PushEvent`, `ReRenderAction`, `DataVersion` |
| Zero 032 | Not built (§8) | Schema id, `VisitorClass`, `cacheKey`, `Audience` |
| Zero 048 | `/_ever/api/v1/{pages,view,surfaces}` of the project's runtime | Consumed unchanged (R72, R101) |
| Identity adapter | [spec 009](../009-ever-auth-adapter/spec.md) | `whoami` and the GitHub token (R21, R109) |
| Entry URLs | The web app | `/sign-in`, `/sign-up`, `/` (R12) |
