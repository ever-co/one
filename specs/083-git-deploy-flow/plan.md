# Plan H62: one-flow Git deploy

Spec: [spec.md](spec.md).

**Names.** This plan uses the action names of deviation D1 (§12): `deploy-flow.detect|plan|create|get|list|diagnose|
search_public`, permissions `deploy-flow:read` and `deploy-flow:create`. Spec decision 12's `flows.*` and `flows:*`
belong to H61's plugin `flows` (and H49 uses `flows.create|list|get`). REST stays `/v1/deploy-flow/…` as the spec says.

## 1. Shape

```text
 console │ CLI │ REST │ MCP ──▶ action layer (ActionRegistry + TenancyAuthorizer): one action per call
 ① detect ─ RepoReader slot (contract vcs, filled by sources) ─▶ VcsProvider: github │ gitlab │ gitea │ git │ fake
            build_detect::detect(tree, presets)        T2 crate, started here; H11 and H42 grow it
            formats::compose::read(files, vars)        T2 crate of H05; H37 extends it
            action compute.targets.capabilities        compatibility with the chosen target
 ② plan ─── PreflightChecks slot (contract preflight) ─▶ checks in sources │ resources │ compute │ deploy-flow
            ActionRegistry: the permission of every planned action, authorised for the caller
 ③ create ─ Starter ─▶ program deploy-flow.create ─▶ invoke(): sources.connect, projects.create,
            resources.environments.create, resources.create (database, app), variables.set, domains.attach (H06)
            DeployRequests slot (contract deploy, H10) ─▶ deployments.pipeline ─▶ Builds (H11) ─▶ rollout (H03)
 ④ follow ─ the flow record; Starter::get(deploy program); ResourceCatalog (address); Explainers slot
```

`deploy-flow` depends on no plugin. It reaches others through four slots in contracts (`RepoReader`,
`PreflightChecks`, `Explainers`, `DeployRequests`), the `ResourceCatalog` slot, and actions run with `invoke` as the
person who asked. Every cross-plugin write is that plugin's own action, so permissions, audit and outbox stay theirs.

## 2. Data model (`p_deploy_flow`)

| Table | Columns |
|---|---|
| `flows` | `id dfl_…`, `workspace_id`, `created_by` (account), `principal jsonb` (the request's principal, replayed by the program), `surface` (`console`, `cli`, `api`, `mcp`, `assistant`), `status` (`detected`, `planned`, `applying`, `succeeded`, `failed`, `canceled`), `input jsonb` (repository or image, ref, root, target, overrides, variable names with `value_source`: never a value), `detection jsonb`, `findings jsonb`, `plan jsonb`, `plan_hash`, `program_id`, `result jsonb` (project, environment, resource and database ids, deployment, commit, `address`, `address_reason`), `diagnosis jsonb`, `idempotency_key`, `request_hash`, `created_at`, `updated_at`, `finished_at` |
| `steps` | `flow_id`, `seq`, `op`, `subject`, `state` (`pending`, `running`, `done`, `reused`, `skipped`, `failed`, `undone`), `object_id`, `detail jsonb`, `error`, `started_at`, `finished_at`; key `(flow_id, seq)` |
| `pending_values` | `flow_id`, `name`, `sealed` (the installation's `Sealer`, associated data `deploy-flow:<dfl>:<name>`), `created_at`; key `(flow_id, name)` |

Indexes: `flows (workspace_id, created_at desc)`, unique `flows (workspace_id, idempotency_key) where idempotency_key
is not null`, `flows (status, updated_at)`. Retention (job `deploy-flow.prune`, daily): flows still `detected` or
`planned` after 7 days are deleted; finished flows are kept 90 days; `idempotency_key` is set to null after 30 days;
`pending_values` are deleted by the step that consumes them, at the flow's end, and after 24 hours in any case.
`detection` holds conclusions only (file names, booleans, ports, versions): no file content. `dfl_` is registered in
`ObjectResolvers`. Every write appends its event to the outbox in the same transaction: `deploy-flow.detected`,
`.planned`, `.started`, `.step`, `.succeeded`, `.failed` (fields `id, status, step, op, state, at`; never inputs), topic
`deploy-flow:<workspace>`.

## 3. Contracts

**`crates/contracts/preflight`** (new, T1):

```rust
pub enum Level { Blocker, Warning, Info }
pub enum Next { ConnectGit, SetVariable, SetPortValues, PickPort, PickRoot, SetBuild, PickTarget, ChangeName, VerifyDomain, Ready }
pub struct Finding { pub code: String, pub level: Level, pub subject: String, pub fix: String, pub next: Option<Next>, pub check: String }
pub struct PreflightInput { workspace, principal, kind, builder, target: Option<String>, source: Option<SourceFacts>,
    ports: Vec<PortWant>, variables: Vec<VariableWant { name, required, has_value }>, names: Names { project,
    project_exists, environment, resource }, domain: Option<DomainWant>, database: Option<DatabaseWant> }
#[async_trait] pub trait PreflightCheck: Send + Sync { fn id(&self) -> &'static str;
    fn applies(&self, input: &PreflightInput) -> bool { true }
    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError>; }
pub struct PreflightChecks;   // slot: register(check), run(input) — each check 3 s, all 8 s, in parallel;
                              // an error or a timeout is one Warning `check_unavailable` naming the check
pub struct Explanation { pub cause: String, pub fix: String, pub next: NextStep }   // fix_variable, retry, change_port,
pub enum NextStep { FixVariable, Retry, ChangePort, IncreaseMemory, AskOperator }  // increase_memory, ask_operator
pub struct FailureFacts { phase, exit_code, message, last_lines: Vec<String>, resource_kind, port }
#[async_trait] pub trait Explainer: Send + Sync { fn id(&self) -> &'static str;
    async fn explain(&self, facts: &FailureFacts) -> Option<Explanation>; }
pub struct Explainers;        // slot: first match wins, in registration order (H11's rules before the flow's own)
pub mod testing { ScriptedCheck, ScriptedExplainer }   // feature `testing`
```

The fake provider is the plugin `preflight-fake` (on with `{"enabled": true}` or `ONE_PREFLIGHT_FAKE=1`, never in
production): `POST /v1/preflight-fake/findings` scripts findings by check id; `/explanations` scripts an explanation.

**Check providers** (each registers into `PreflightChecks` at `init`; the owner is the plugin that owns the data):

| Check | Codes (level) | Owner | Phase |
|---|---|---|---|
| `source.access` | `source.private` (blocker, next `connect_git`), `source.connection_broken` (blocker), `source.rate_limited` (warning) | `sources` | 3 |
| `source.ref` | `source.ref_missing` (blocker), `source.empty` (blocker) | `sources` | 3 |
| `names.free` | `name.taken` (blocker, next `change_name`), `environment.missing` (info: will be created) | `resources` | 3 |
| `target.ready` | `target.missing`, `target.unhealthy`, `target.cannot_run` (kind or arch), `target.no_builder` (blockers), `target.no_public_ingress` (warning) | `compute` | 3 |
| `variables.required` | `variable.required_empty` (blocker, next `set_variable`, one per name) | `deploy-flow` | 3 |
| `permissions` | `permission.missing` (blocker, names the action and token) | `deploy-flow` | 3 |
| `pipeline.ready` | `deploy.unavailable` (no `DeployRequests` provider and not an image digest), `builder.unavailable` (a Git kind and an empty `Builds` slot): warnings that turn `deploy` into a `skipped` operation | `deploy-flow` (reads the `DeployRequests` and `Builds` slots) | 4 |
| `target.ports` | `port.in_use` (blocker for a published port, warning otherwise), `port.unknown` (info) | `compute` | 6 |
| `domain.verifiable` | H06's `dns.missing`, `dns.elsewhere`, `dns.proxied` (an addition to H06) | `domains` (H06) | 7 |
| `quota` | `quota.exceeded` | `billing` (H24) | after H24 |

**`crates/contracts/vcs`** (an addition to H08): `VcsProvider::search_public(query, page) -> Vec<SourceRepo>` (default
`unsupported`); slot `RepoReader` (provider trait `RepoReadProvider`, filled by `sources`): `locate(workspace, input,
connection) -> Option<LocatedRepo { host, repo, connection, visibility, default_branch, base_url }>`, `branches`,
`resolve_ref`, `tree(…, commit, path, limit)`, `blob(…, commit, path, max_bytes)`, `search_public(host, query, page)`.
With `connection: None` the provider uses `SourceCx` with `Credential::None`; `locate` first tries the workspace's
connections of that host (installation, then token, then basic; at most 5), then anonymous. A host that has no file API
(`vcs-git`) answers `unsupported` for `tree` and `blob`.

**`crates/contracts/deploy::workload_target`** (an addition to H03): `ports_in_use(cx, target) -> Vec<PortUse { port,
protocol, by }>`, default `Unsupported`; `workload-fake` reports its subjects' published ports plus `busy_ports` from
the target's config.

## 4. Detect

1. **Locate.** A URL is parsed by each provider's `parse_url`, then `parse_repo_url`; `host:owner/name` and an
   image reference (`…/…:tag` or `@sha256:`) are accepted. `RepoReader::locate` answers the repository or nothing.
   Nothing → `next_actions: [connect_git]` ("not found, or private"), and the flow record says so.
2. **Ref.** The given ref or the default branch; `resolve_ref` pins one commit; every read below is at that commit.
3. **Tree.** One `tree("", 5,000)`. Truncated → `truncated: true`, root search limited to depth 3.
4. **Roots.** Directories at depth ≤ 3 holding a manifest, a `Dockerfile`, a stack file or `index.html`; workspace
   declarations (`package.json` `workspaces`, `pnpm-workspace.yaml`) and `turbo.json` / `nx.json` set `monorepo`.
   At most 20 candidates, those with a start command first. More than one runnable candidate and no root given →
   `pick_root`.
5. **Read set** for the chosen root, in this order, through `BudgetTree` (40 files, 2 MiB, 256 KiB per file, 10 s for
   the whole detect; a larger file is listed as skipped): the stack file (`compose.y*ml`, `docker-compose.y*ml`) and
   its override; `Dockerfile`; manifests (`package.json`, `pyproject.toml`, `requirements.txt`, `Pipfile`, `go.mod`,
   `Cargo.toml`, `Gemfile`, `composer.json`, `mix.exs`, `deno.json`); version files (`.nvmrc`, `.node-version`,
   `.tool-versions`, `mise.toml`, `.python-version`, `rust-toolchain.toml`, `.ruby-version`, `global.json`); the
   files that the matched presets' `match_content` items name; the sample variables file (first of `.env.example`,
   `.env.sample`, `.env.template`, `.env.dist`, `example.env`; 64 KiB); `Procfile`; `ever.yml`. Lock files count by
   name from the tree and are never read.
6. **Rules, first match decides `kind` and `builder`:** an image reference → `image` / `image`; a stack file at the
   root → `stack` / `stack`; a `Dockerfile` → `app` / `dockerfile` (port from the first `EXPOSE`; presets still
   fill `framework`); a strong preset match → the preset's end state (`static` → `static` / `static`, else `app` /
   `detect`; H42's builder `framework` replaces `detect` when H42 is built); a manifest with no preset → `app` /
   `detect` from the language module; `index.html` alone → `static` / `static`; else `kind: null`, finding
   `detect.unknown_layout` (blocker, next `set_build`, deviation D2). A host without a file API answers
   `detect.no_file_api` with `set_build`.
7. **Port:** the person's choice → the stack's primary service → `EXPOSE` → the preset's `server.port` → a `PORT`
   default in the sample file (the number only) → the language default (Node 3000, Python 8000, Go 8080, Ruby 3000,
   PHP 8080, static 8080; never the static server's for a Dockerfile build) → none: `pick_port`, and the
   app is planned with no port, as a worker: no route (a Dockerfile with no `EXPOSE`, say). A Dockerfile app with
   no port also gets the warning `detect.no_port` (`pick_port`): a base image's `EXPOSE` is not read.
8. **Variables.** The parser (`build_detect::sample_env`, H09's dotenv grammar) keeps per line the name and three
   booleans; the value bytes are dropped inside the parser. `required` = empty or a placeholder (`changeme`, `<…>`,
   `your_…`, `xxx`, `todo`) or a `# required` comment above it; `has_default` = otherwise; `secret_like` = the name
   matches `SECRET|TOKEN|PASSWORD|PASS|KEY|PRIVATE|SALT|CREDENTIAL` and not `PUBLIC`. Stack references add names
   (`${V}` required, `${V:-d}` has a default); presets add `generated_env`. Names an attached database provides
   are marked `provided_by: database`.
9. **Wants** from dependency and variable names only (`pg`, `postgres`, `psycopg*`, `asyncpg`, `DATABASE_URL`,
   `POSTGRES_*` → postgres; `mysql2`, `MYSQL_*` → mysql; `mongoose`, `MONGO*` → mongodb; `ioredis`, `redis`,
   `REDIS_URL` → cache). A stack's own database service is part of the stack, not a want.
10. **Compatibility** against the target (default: the environment's default placement, else the workspace's): action
    `compute.targets.capabilities`; items for `build` (none and no build capacity), `public_ingress`, `volumes` (a
    stack with volumes), `arch`. `public_ingress` is a need only when the deploy has a route: a stack, or any other
    kind with a port (the plan makes a route only for a port). An app with no port (a worker) has nothing to expose,
    so a target without public ingress runs it.
    The same rule answers each target the team can use, before one is chosen (`deploy-flow.targets`).
11. **Answer:** spec decision 2's fields plus `evidence` (file → what it decided), `roots`, `branches` (first 100),
    `read { files, bytes, ms, truncated }`, `next_actions` (`ready` when nothing else is left).

**Presets and the detector** come from `crates/build-detect` (H11 decision 8; H42 decisions 18–19). H62 phase 2 starts
it with exactly the designed API: `FileTree` (list and read with limits), `MemoryTree`, `BudgetTree`, `RemoteTree` (over
`RepoReader`), `BuildPlan` (H11 decision 8 fields; `dockerfile` stays `None` until H11's generator), the preset document
of H42 decision 18 with the `every`/`some`/`supersedes`/ `weak` evaluator of decision 19 as `detect(tree, presets) ->
Detection`, built-in presets as JSON under `presets/` (`nextjs`, `nuxt`, `sveltekit`, `astro`, `vite`, `html`,
`express`, `nestjs`, `fastapi`, `django`, `flask`), and language modules `node`, `python`, `go`, `static`, `procfile`
(versions, install, build, start, default port). H11 adds the remaining languages, the Dockerfile generator and the
golden corpus; H42 adds the remaining presets and the `frameworks` plugin, whose `Presets` slot then replaces the
built-in list in `deploy-flow` (the call does not change). **The Compose reader** `crates/formats::compose` is H05's
(spec 026 decision 17; H37 extends it): services, image, build context, ports (`a:b`, ranges, long syntax), volumes,
environment names, `depends_on`, unresolved variables; `include`, `extends` and profiles reported as `unsupported`; YAML
read by a pass over `yaml-rust2`'s events (MIT/Apache-2.0, already a workspace dependency), one at a time, never by a
reader that recurses, and built into `serde_norway`'s value from that pass's own events (one parser). Before any alias
is copied, it refuses a file nested deeper than 128 levels, that writes more than 4 MiB of text once its tags are
spelled out, or whose aliases would add more than ten times what the whole file writes, counted in nodes and in bytes of
text, with a floor of 50,000 nodes and 1 MiB for a smaller file and a ceiling of 100,000 nodes and 16 MiB for any (a
bound that grows with the file, up to a fixed most: exponential growth is what it stops). The plan reads a stack's ports
after interpolation, in Compose's own order: the person's values, then the repository's `.env`, then the stack's inline
default (`:-`, `-`), then the sample file (`.env.example`) last, only for a variable nothing else gave; **for the
variables a `ports` entry names only**, in memory. Only the resulting port is kept (its numbers, and a host address or a
protocol, each checked: an IP address, or none, which binds every interface as Compose reads it, and `tcp` or `udp`),
with a note of the source that gave each variable (one from the sample file is a guess). An entry left unresolved
(without values, any entry with a variable) publishes nothing and is a finding at it, never a guessed port; the
container port the file writes with no variable is kept, unpublished, as Compose runs it, and a long form's published
port with it when no variable is in that port or its host address.

## 5. The plan document and `plan_hash`

`deploy-flow.plan` takes the flow id (or the detect input, and detects inline) plus the person's choices, runs the
pre-flight checks and answers:

```json
{ "version": 1, "flow": "dfl_…", "source": { "host", "repo", "connection", "ref", "commit", "root" },
  "operations": [ { "seq", "op", "subject", "action", "permission", "input", "reuse": false, "after": [seq] } ],
  "skipped": [ { "op", "subject", "reason" } ], "findings": [ … ], "not_done": [ "…" ], "plan_hash": "…" }
```

Operation types, in apply order: `ensure_connection` (deviation D3), `create_project`, `create_environment`,
`create_database`, `create_resource` (one per app, static or stack; one `app` per service until H05's `stack` kind
exists), `set_variable` (by name, with `value_source`: `given`, `generated`, `reference`, `default`), `bind_domain`
(`generated` or `custom`), `register_trigger`, `deploy`. `input` is the exact action input that will be sent, with
`${given}` in place of a value. `skipped` carries every reason a thing is not done (`exists`, `edge_unavailable`,
`build_block_unavailable`, `no_connection_for_push`, `deploy_unavailable`, `builder_unavailable`; for a stack, a start
command or a builder asked, `stack_runs_its_services` and `stack_builds_its_services`). `not_done` is the fixed list of what a flow
never does (copy data, change DNS, delete anything that existed). `plan_hash` = SHA-256 of the canonical JSON (sorted
keys, no whitespace) of `{version, source without commit, operations}`: the commit, findings and texts are left out,
so a new push between plan and create does not refuse the create (the deploy takes the head and records its commit).

## 6. The create program (`deploy-flow.create`)

`deploy-flow.create` (REST `POST /v1/deploy-flow/flows`, `Idempotency-Key` header mapped to the input field
`idempotency_key`): with a known key, the stored answer (`202`, the same flow); the same key with another body →
`409 idempotency_mismatch`. It re-plans, refuses `409 plan_changed` (with the new plan) when the hash differs, refuses
`422` with the findings when any is a blocker (nothing created), seals given values into `pending_values`, writes the
flow `applying`, its `steps` and starts the program in one transaction, and answers `202 { flow, status, poll }`.
`deploy-flow.create { flow }` on a `failed` flow is the retry: a new program run that skips `done` and `reused` steps.

| Label | Calls | Idempotency |
|---|---|---|
| `connection` | `sources.connect` (kind `none`) when no connection of the host exists | `request_key` `dfl_…:connection` |
| `project` | `projects.create` (kind `app`) | `request_key` `dfl_…:project` |
| `environment` | `resources.environments.create` (custom names only) | `request_key` |
| `database` | `databases.create` when the action exists (H14), else `resources.create` kind `database` | `request_key` |
| `resources` | `resources.create` per resource; spec: `source` (connection, repo, ref, `root_dir`, `auto`), `processes[0]` (start command, port), `routes[0]` (`expose: public`), `build` when the kind schema has it (H11) | `request_key`; labels `one.ever.co/flow=<dfl>` |
| `variables` | `variables.set` per name (resource scope): a given value read from `pending_values` and deleted in the step's transaction; `generator` for generated; `${{ <db>.url }}` and the engine's other outputs as references | set by name is an upsert |
| `domain` | generated: none (the route carries it; the address is read in `follow`); custom: `domains.add` + `domains.attach` (H06) | H06's own uniqueness |
| `trigger` | none (the source's `auto: push` is in the spec); waits ≤ 60 s for `sources.check` to report a `delivery` | read only |
| `deploy` | `DeployRequests::request(DeployOrder { trigger: manual or api, trigger_detail: { flow }, source: head or image, key: "dfl_…:deploy" })` | H10's `request_key` (D2 of spec 031) |
| `follow` | `Starter::get(program)` every 5 s (deadline 45 min); on `ready`: the resource's `url` output → `result.address` | read only |
| `diagnose` | on a failed deploy: `Explainers`, last lines, `next` → `diagnosis`; the flow ends `failed` | read only |

Each step invokes as the stored principal, so the person's own permission is checked for every action (decision 12),
makes its call before it writes, and records `object_id` and the step's state in the same transaction as its
transition. **Compensation** (`on_fail` and `on_cancel`, label `undo`): only when the failure came before `deploy`
started; in reverse order it removes what this flow created (`done`, never `reused`): resources with
`resources.delete` (the database never ran, so `no_export` is safe) unless a deployment the flow did not start uses
one, the project when it holds nothing else; each removal is idempotent and audited with the flow id. The
workspace's public connection stays (another flow may plan to reuse it, and it
holds no credential); what `undo` keeps, and why, is on the flow's result. From `deploy` on, nothing is removed: the
flow ends `failed` with its diagnosis and can be retried.

**Crash points** for the harness (A-H62-4): every label × `BeforeStep`, `BeforeCommit`, `AfterCommit`, plus `undo`
after each of the first four labels. Each run ends with exactly the plan's objects (one project, one resource per
`create_resource`, one database, the variables by name, one deployment), compared by `request_key` and labels.

**Without H10's pipeline:** an image by digest deploys with `deployments.rollouts.start` (H03) and `follow` waits on
that program; a Git kind plans `deploy` as skipped `deploy_unavailable` and the flow ends `succeeded` with
`address_reason`. Without a builder (H11), Git kinds plan `deploy` as skipped `builder_unavailable` the same way (the
plan says so before anything is created); `deploy-fake`'s `FakeBuilder` (H10 phase 1) fills `Builds` in tests, so the
whole flow runs there.

## 7. What H62 needs from other specs

| Need | Spec | Stand-in |
|---|---|---|
| Tree, blob, ref, branches of a repository through a connection | H08 | — |
| Anonymous reads of a public repository | H08 | `RepoReader` slot (phase 1) |
| Public search by name | H08 | `search_public` (phase 1 fake; phase 8 hosts) |
| A Git source on a resource | H08 | `ensure_connection` (D3) |
| Push trigger (bindings, hook programs, polling) | H08 | — |
| Projects, environments, resources | H01, projects | `request_key` (phase 4) |
| Durable programs and `ProgramHarness` | H02 | — |
| Targets, capabilities, placement validation, rollout | H03 | — |
| Ports in use on a target | H03 | `ports_in_use` default (phase 6) |
| Variables, generators, references, sealing | H09 | — |
| Pipeline (`DeployRequests`, `Builds`), release mode default | H10 phases 1 and 4 and an addition to H10 (§13) | `deployments.rollouts.start` for digests |
| Builds, the `build` block, kind `static` | H11 phases 2 and 4 | build settings in the plan, listed `skipped` |
| Detector and presets | H11, H42 phase 3 | `crates/build-detect` started in phase 2 |
| Failure rules | an addition to H11 (§13) | the flow's own `Explainer` (phase 8) |
| Compose reader; kind `stack` | H37 phase 1; H05 | `crates/formats::compose` (phase 6); one `app` per service |
| Databases | H14 | `resources.create` kind `database` |
| Generated and custom domains | H06 | `bind_domain` skipped `edge_unavailable` |
| Quotas | H24 | no `quota` check |
| HTTP idempotency layer | H36 decision 8 | the key on the flow row |
| MCP tools from actions | mcp plugin | — |

## 8. Console (`packages/plugins/deploy-flow`)

Conventions of spec 046: states are `StatusChip`s, empty lists have an action, `PlanPreview`, `CopyAsCli`,
`ProblemState`, `DataTable`; under 640 px dialogs are full-screen sheets and touch targets are 44 px. The plugin
calls REST only (it imports no other plugin). Entries: the empty workspace's "Deploy something → Git repository"
(H25 decision 15), `/projects/new` ("From a Git repository"), a project's "+" menu. Routes `/deploy/git`,
`/projects/:p/deploy/git` (project fixed), `/deploy/flows/:id`.

1. **Repository.** One field "Repository address or name", focused. A name without `/` searches public repositories
   (`GET /v1/deploy-flow/search`, 300 ms debounce; host select, GitHub first, only hosts that search). Tab "Your
   repositories" when the workspace has connections (`/v1/sources/connections`, `/v1/sources/repos`). States:
   searching (skeleton rows), results (compact `DataTable`: name, owner, default branch, visibility), none ("Nothing
   public matches. Paste the address, or connect a Git host" → `/settings/git`), rate limited ("The host limits
   anonymous reads. Connect your account"), error (`ProblemState`, Retry). "Continue" runs detect ("Reading the
   repository, at most 10 s").
2. **Settings on one screen**, in decision 5's order, each section with chips naming the files that decided it:
   detected (kind, framework, builder; "Change"), target (default preselected; unhealthy or incompatible targets
   disabled with the reason; none: `EmptyState` "No place to run this yet" with "Attach a server" and "Connect a
   cluster"), branch, root (monorepos only: candidates with their framework), build and start (monospace), port (a
   stack: services with published → target ports, a "primary" radio, an "in use" chip, an "own domain" box),
   variables (name, required, value input, password-style when `secret_like`, Generate, source chip; "N required
   variables are empty" blocks review), database (create on the same target with engine and version / use an
   existing one / none; the variables it provides), domain (generated with the name it will get, or "use my domain"
   with the live DNS check; without the edge: "available once the edge is installed"), push to deploy (on with a
   connection; off and explained for a public repository), names (project, environment `production`, resource).
   Desktop: two columns with a sticky summary card (objects to create, blockers). Phone: one column, collapsible
   sections, the primary button in a bottom bar. Footer: "Review plan", `CopyAsCli`.
3. **Plan review.** `PlanPreview` of the operations, "Will not do", findings by level; each blocker's fix scrolls to its
   field. "Deploy" is disabled while a blocker is listed; it sends the hash and an `Idempotency-Key` made once per
   screen, so a double click or a retry makes one flow. `409 plan_changed` shows the new plan: "Review again".
4. **Follow.** Steps as `StatusChip` domain `step`, live on `deploy-flow:<workspace>` with a 5 s poll fallback; also in
   the activity centre (the program). Success: the address as a link, "Open project", and the "keeps, replaces,
   deletes" table (decision 10). Failure: a diagnosis card (step, cause, fix, last lines in `CodeView`) whose `next`
   button opens the variable, the port setting or the memory setting, retries, or opens the operator chat (H52;
   docs link without it). Missing permission: `ProblemState` naming the action and the token.

## 9. CLI and MCP

`ever-one deploy <repository> [--ref B] [--root DIR] [--project P] [--env E] [--name N] [--target T] [--port N]
[--var NAME=value | NAME=-]… [--generate NAME]… [--database create|none|res_…] [--domain generated|HOST] [--no-push]
[--plan] [--yes] [--key K] [--no-wait] [--json]`. It shares the subcommand with H08's `deploy --dir`: `<repository>` and
`--dir` are an exclusive group. It prints the detection, then the plan; `--plan` stops there (exit 0); without `--yes`
it asks on a terminal and refuses elsewhere (exit 1). The key defaults to a ULID per invocation, reused by its own
retries. It follows `GET /flows/{id}` every 2 s and prints each step change; exit 0 with the address, 1 on blockers
(findings printed), 2 on failure (diagnosis printed). `NAME=-` reads the value from stdin; values are never echoed.
**MCP:** the actions are the tools (`deploy-flow__detect`, `__plan`, `__create`, `__get`, `__list`, `__diagnose`,
`__search_public`); `create` answers `{ flow, status, poll }`; `get` carries `steps` and `diagnosis.next`, so an agent
polls without parsing prose. A stack's `port_values` (the values for the variables its `ports` entries take) are
write-only, as `values` is: the assistant is not offered them and picks the stack's primary service with `port`. MCP
lists each action's whole schema, so an MCP caller can pass them, as it passes a create's `values`; `port` works there
too.

## 10. Phases

| Phase | Content | Needs |
|---|---|---|
| 1 | seams: `preflight` contract, `preflight-fake`, `RepoReader`, `search_public`, `vcs-fake` visibility and fixtures | existing code only |
| 2 | `crates/build-detect` start: trees, presets, language modules, sample file parser, fixture corpus | nothing |
| 3 | plugin `deploy-flow`: detect, plan, get, list, checks in `sources`, `resources`, `compute`, REST, retention | phases 1 and 2 |
| 4 | create: `request_key` additions, the program, idempotency, values, compensation, retry, deploy and follow | phase 3; the deploy of Git kinds: H10 phase 1 |
| 5 | surfaces: CLI, console flow and follow page, docs `docs/platform/deploy-from-git.md` | phase 4 |
| 6 | stacks: `formats::compose`, primary port, per-service domains, `ports_in_use`, `target.ports` | phase 4; H37 phase 1 when built; `stack` kind: H05 |
| 7 | engines as they are built: H14 databases, H06 domains and `domain.verifiable`, H24 quota | H14, H06, H24 |
| 8 | explanations and keeps/replaces/deletes; public search on hosts | phase 4; H11's failure-rule table registers when built |

## 11. Tests

- **Fixtures** are repositories loaded into `vcs-fake` from `crates/plugins/deploy-flow/fixtures/repos/<name>/`
  (`nextjs-app`, `express-api`, `fastapi-app`, `django-app`, `go-service`, `vite-spa`, `html-site`, `dockerfile-app`,
  `compose-stack`, `pnpm-monorepo`, `unknown-layout`, `many-manifests` (60 manifests: the 40-file cap), `env-sentinel`
  (a sample file whose values hold a sentinel string), `private-app`), each with the expected `detection.json`.
- **Phase 1:** `RepoReader` through a connection and anonymously; a private fake repository is invisible anonymously
  (control: visible through a token connection); the `preflight` slot's budget and timeout (a check that sleeps).
- **Phase 2:** golden detections on `MemoryTree`; `BudgetTree` stops at 40 files and 2 MiB (control: a 39-file read
  passes whole); the sample parser keeps no value (the sentinel is absent from its output; control: present in the
  input).
- **Phase 3 (real Postgres):** A-H62-1 table counts before and after detect and plan in every schema (control: create
  changes them); the vcs-fake read counters stay within the bounds; A-H62-2's private case answers `connect_git` and
  creates nothing; tenancy 404s; findings of every check through `preflight-fake`.
- **Phase 4:** A-H62-3 objects after create equal the plan; another input with the confirmed hash → 409; the same key
  twice → one flow (and a different body → 409); A-H62-4 with `ProgramHarness` at every crash point; A-H62-5 per
  blocker, nothing left (control: without the blocker the objects exist); A-H62-6 the sentinel appears in no table of
  any schema, no program state or event, no outbox payload, no audit row (control: the variable's name does);
  compensation before `deploy`, none after; retry after a failure.
- **Phase 5:** A-H62-8 the same input through REST, CLI and MCP gives equal flow records (ids and times aside); console
  e2e on 1470×695 and 390×844, light and dark, axe and keyboard; `CopyAsCli` output reproduces the flow.
- **Phase 6:** A-H62-7 ports after interpolation (control: a fixture value in `.env` is not stored), the primary port
  picker, `port.in_use` from `workload-fake`'s `busy_ports`.
- **Phase 8:** each rule of the flow's `Explainer` on recorded failure facts; `deploy-flow.diagnose` equals the console
  card's data.

## 12. Deviations proposed

| # | Spec text | Problem in the code | Proposal |
|---|---|---|---|
| D1 | Decision 12: actions `flows.*`, permissions `flows:read`, `flows:create` | H61's plugin is `flows` (`flows.list|get|…`, `flows:read|write|run`) and H49 adds `flows.create|list|get`. `ActionRegistry::register` silently replaces an action of the same name, and the plugin host accepts a permission only as `<plugin id>:<verb>` or under a declared prefix. | Actions `deploy-flow.*`, permissions `deploy-flow:read`, `deploy-flow:create`; MCP tools `deploy-flow__*`. REST and CLI unchanged. |
| D2 | Decision 2's `next_actions` codes | An unknown layout or a host without a file API has no code that tells the caller what to supply; pre-flight blockers on the target, a name or a custom domain have none either. | Add `set_build` (give build and start commands, or add a Dockerfile) to `next_actions`; findings may also carry `pick_target`, `change_name`, `verify_domain`. Additive; decision 11's failure codes are unchanged. |
| D3 | Decision 4's operation list; decision 3 "no connection" | The source block requires `connection: con_…` (H08 schema); a resource cannot name a public repository without a connection row. | Operation `ensure_connection`: the workspace's kind-`none` connection for that host, reused when it exists. The person is still never asked for a connection. Making `connection` optional in H08's schema was rejected: routing, checkout and polling all key on it. |

## 13. Additions to other specs (additive)

| Spec | Addition | Built in |
|---|---|---|
| H08 | Slot `RepoReader` (`crates/contracts/vcs/src/slots.rs`) filled by `sources`; `VcsProvider::search_public` (default `unsupported`) in `vcs-fake` (phase 1), `vcs-github`, `vcs-gitlab`, `vcs-gitea` (phase 8); `vcs-fake` answers anonymous reads of a private repository with nothing, and counts reads per repository; `vcs-github` reads public blobs from its raw-content address and takes an optional `public_token` (config) for API calls, because 40 anonymous API calls per detect exhaust the host's anonymous limit within the hour; checks `source.access`, `source.ref` in `sources`; `sources.connect` accepts `request_key`; `ever-one deploy` holds `<repository>` and `--dir` as an exclusive group | H62 phases 1, 3, 4, 5, 8 |
| H01 and `projects` | `projects.create`, `resources.environments.create`, `resources.create` accept `request_key` (≤ 64 characters; the same key in the workspace answers the first object for 30 days); check `names.free` in `resources`; the keeps/replaces/deletes table per kind (`KindRegistration::lifecycle`, default derived from the spec: volumes kept, image replaced, variables kept, container files replaced) | H62 phases 3, 4, 8 |
| H03 | `WorkloadTarget::ports_in_use` (default `Unsupported`) and `workload-fake`'s `busy_ports`; checks `target.ready`, `target.ports` in `compute` | H62 phases 3, 6 |
| H05 | Until the `stack` kind exists a stack plans as one `app` per service in one environment (`depends_on` kept); the stack kind's registration makes the plan one `stack` resource | H62 phase 6; H05 |
| H06 | Check `domain.verifiable` (H06's DNS messages) in `domains`; the generated host reaches the app's `host` and `url` outputs, which the flow reads as its address | H06 |
| H09 | `build_detect::sample_env` follows H09's dotenv grammar (names only) until `secrets` exports its parser to a T2 crate; then both use that one | H62 phase 2 |
| H10 | The flow's first deploy is a `DeployOrder` with `trigger_detail.flow` and key `<dfl>:deploy`; the first deploy waits for health (release mode by default) before `ready`, so the flow reports an address that answers | H10 phases 1, 4 |
| H11 | `crates/build-detect` begins in H62 phase 2 with the designed API (`FileTree`, `BuildPlan`, language modules `node`, `python`, `go`, `static`, `procfile`); H11 adds the other languages, the Dockerfile generator and the golden corpus; H11's failure-rule table registers as an `Explainer` in `crates/contracts/preflight`; the `build` capability feeds `target.ready` | H62 phase 2; H11 phase 4 |
| H14 | `databases.create` accepts `request_key`; the engine's outputs (`url`, `host`, `port`, `user`, `password`) are the flow's connection references | H14 |
| H24 | Check `quota` in `billing` | H24 |
| H25 | "Deploy something → Git repository" and `/projects/new` "From a Git repository" open `/deploy/git` | H62 phase 5 |
| H36 | `deploy-flow.create` maps `Idempotency-Key` to its input; when the HTTP idempotency layer is built it also wraps the route; the surface matrix lists the seven actions | H62 phase 4; H36 |
| H37 | `crates/formats::compose` (H05's reader, the subset of §4) is what H62 phase 6 reads; H37 grows it to decision 8 | H62 phase 6 |
| H42 | The preset document (decision 18) and evaluator (decision 19) begin in `crates/build-detect::presets` in H62 phase 2 with eleven presets; H42 adds the rest; its `Presets` slot replaces the built-in list in `deploy-flow` when `frameworks` is composed | H62 phase 2; H42 phase 3 |
| H52 | `deploy-flow.diagnose` is evidence for the operator; `next: ask_operator` opens the chat; Q-H62-1's drafts come from the operator only when the workspace enabled it | H52 |
| H61 | The action and permission names of D1 leave `flows.*` and `flows:*` to H61 | — |
