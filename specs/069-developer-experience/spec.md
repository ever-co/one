# Spec H48: Developer experience — the production runtime on the laptop, the project as a file with plan and apply, staged edits, deploy before sign-up, and docs an agent can read

**Parents:** [H36](../057-programmability/spec.md), [H37](../058-import-export/spec.md),
[H42](../063-framework-output-contract/spec.md), [H43](../064-functions/spec.md),
[H44](../065-bindings-app-primitives/spec.md), [H52](../073-ai-operator-agent-access/spec.md) (change sets),
[H01](../022-resource-model/spec.md) (Q-H01-1); the H48 row of the [README](../hosting/README.md).

---

## 1. What this adds

Today a developer tests against a deployed environment, a console edit takes effect one field at a time, the project
definition lives only in One's database, and nothing deploys before an account exists. H48 closes those gaps.

| Piece | Where |
|---|---|
| **`ever-one dev`**: production's function runtime and binding gateway run locally, with local engines, remote bindings, variables and hot reload | new T2 crate `crates/dev-runtime`; feature `dev` of `crates/one-cli` |
| **Dev sessions and tunnels**: grants for remote bindings, development secret leases, a public URL for a local port | new plugin `devlink` (`p_devlink`) |
| **Configuration as code**: the project file, plan and apply, drift, the round trip, installation-wide Git sync | new plugin `configsync` (`p_configsync`); contract `crates/contracts/configsync` |
| **Staged changes**: a console edit lands in a draft change set; diff, apply once, discard, undo | `changesets` (H52's plugin, grown); slot `Staging` in `crates/plugin-api` |
| **Deploy buttons and claimable deployments** | new plugin `claims` (`p_claims`) |
| **Importers and migration**: more format readers, pull from another platform's API on the client, bundle preview, adoption without a restart, the checklist | `crates/formats`, `imports` (H37's, grown) |
| **Docs for AI agents**: index file, a Markdown twin of every page, copy-as-prompt, skills, search; also for a self-hosted install | new plugin `docs`; `apps/docs` build step; `packages/skills` |
| **CLI ergonomics**: `init`, `link`, `status`, `open`, completion, JSON everywhere, `doctor`, the support bundle | `crates/one-cli`; new plugin `diag` (`p_diag`) |

## 2. User scenarios

1. **Production runtime on a laptop (P1).** `ever-one dev` runs function `api` in the production runtime
   with a local `SESSIONS` store and staging's real `DOCS` index, read-only; the same fixture answers alike on a node.
2. **Five edits, one diff (P1).** Five settings changed in `staging` change nothing until one diff is
   reviewed and applied; "Undo" restores all five.
3. **The project as a file (P1).** `ever-one plan` comments "2 to add, 1 to change" on a pull request; the saved plan
   applies after merge; a console edit in between makes it `stale`; a console edit opens a pull request on the file.
4. **A webhook reaches localhost (P1).** `ever-one dev --tunnel --public-path '/webhooks/*'` prints a stable URL; the
   webhook arrives locally; every other path asks for sign-in.
5. **Deploy first, claim later (P2).** An agent with no account runs `ever-one deploy --temporary --prebuilt`, gets a
   URL and a claim link; a person claims it the next day.
6. **A project from another platform (P1).** A repository carrying another platform's project file imports
   with every key mapped or reported and deploys unchanged.
7. **Agents and operators (P2).** `GET /llms.txt` lists every page and `…/previews.md` is Markdown; an operator's
   folder of declarations shows 14 pending changes, is confirmed, and a console edit goes back as a pull request.
   *Tests:* each scenario is an e2e on fakes (`vcs-fake`, `workload-fake`, `edge-sandbox`, a fake clock); controls in §6.

## 3. Decisions

### 3.1 Ownership

1. **Five new plugins, no edge between them:** `devlink` (`dvs_` session, `dvt_` tunnel), `configsync` (`cfb_` file
   binding, `isy_` sync), `claims` (`clm_`), `docs` (no tables), `diag` (`sbn_` bundle). Staging grows `changesets`
   (H52); importers grow `imports` and `crates/formats` (H37). No `token_prefixes`.
2. **One code path locally and in production:** `ever-one dev` runs H43's runtime through H43's driver and H44's
   `crates/binding-gateway`; only the engine behind a primitive and the supervisor differ.
3. **Client code is in the CLI (`ever-one-cli`, feature `dev`); policy is in One:** whatever touches a remote
   environment is a `devlink` action. Nothing here needs a service of ours except decision 45.

### 3.2 `ever-one dev`: what runs

4. **Inputs:** the project file (decision 24), the link (decision 58) and an untracked `.ever/dev.yml` (`remote{}`,
   `ports{}`, `env_file`, `tunnel{}`); state and data live in `.ever/dev/`, which `init` adds to `.gitignore`.
5. **What starts, per resource of the file:**

   | Kind | Local form |
   |---|---|
   | `function`, the function entries of a `site` | H43's runtime, default driver (driver `node` where the platform has no binary, H43 decision 8); one process per project; compatibility date and flags from the spec (H42 decision 31) |
   | `site`, `zero-site`, `static` | the preset's `dev` command with H42's development-server plugin attached; `static` served from its output directory; Zero projects keep `0 dev` as the entry, attached the same way |
   | `app`, `stack` process | `dev.command` on the host (default: the preset's), or a container of the local build with `dev.container: true` (a local engine on the Docker Engine API, H05's client) |
   | `database` | a container of H14's engine image and version with data in `.ever/dev/db/<name>`, or remote (decision 13); neither available → refused by name |
   | `job`, schedules | never scheduled; `ever-one dev run-job <name>` runs one; `--schedules` fires output schedules |
   | H44 primitives | local engines (decision 9) |

6. **The `DevRuntime` implementation (H42 decision 29).** The plugin starts `ever-one dev serve --rpc` (`EVER_ONE_BIN`,
   then `PATH`) and speaks JSON-RPC 2.0 on its standard streams: `start(config) → { url, token }`, `reload({ modules
   })` (a generation swap, H43 decision 22), `dispose()`; `fetch` is HTTP to the loopback `url` with `X-Ever-Dev-Token`.
7. **The runtime binary is downloaded, not bundled:** `GET /v1/devlink/runtime/{os}-{arch}` redirects to the archive
   of the installation's pinned version (H43 decision 11); the CLI verifies the signature (H30), caches it and runs
   H43's `check`. `--runtime-bin <path>` serves air-gapped use.
8. **Validation and addresses.** A framework build's output directory is checked with H42's `output validate`.
   Routed resources listen from 127.0.0.1:8787 upward under `<resource>.localhost`; an H09 reference to a sibling
   resolves to its local address, or to its remote one.

### 3.3 Simulators

9. **A simulator is the production gateway with a local engine.** The gateway runs in mode `dev` on loopback with a
   per-run token (`EVER_ONE_BINDINGS_URL`, H44 decision 11's HTTP form; a Unix socket on Linux and macOS):

   | Binding kind | Local engine | Remote (decision 13) |
   |---|---|---|
   | `kv`, `queue`, `workflow`, `vector`, `analytics`, `cache` (H39) | `sqlite`: a file per store in `.ever/dev/<kind>/` (vectors: exact search, ≤ 100,000; workflows: a local scheduler on the journal) | `kv`, `vector`, `analytics` yes; `queue` produce only; `workflow`, `cache` no |
   | `blob`, `assets` (H39) | H44's `fs` engine on `.ever/dev/blobs/<store>`; the output directory | `blob` yes |
   | `flags` | H44's `snapshot` engine on a local JSON file | yes (evaluate) |
   | `email` | capture: nothing is sent; messages are listed on the dev page | no |
   | `database`, `service`, `private-service` (H47) | decision 5; the sibling process; none | yes |
   | `network` | H43's outbound guard for functions; host processes get the warning "not enforced locally" | — |
   | `inference` (H46), `sandbox` (H45) | none | remote only |

10. **SQLite** is `rusqlite` (MIT) with the bundled library (public domain), compiled only into feature `dev`: never
    in the server and never in One's own tests (constitution VII).
11. **Same suites.** Each `sqlite` engine passes the conformance suite of its H44 contract crate and the local gateway
    the `bindings-data.v1` suite; what an engine cannot honour is declared in its `skips` (`ever-one dev --limits`).
12. **Local data** persists (`ever-one dev reset|seed|export|import`; `--ephemeral` for none); `ever-one dev test --
    <cmd>` runs a command against an ephemeral set and returns its exit code; a dev page lists stores and mail.

### 3.4 Remote bindings, variables and secrets

13. **A remote binding** uses the real resource of a chosen environment: `--remote NAME=staging`, `--remote-env
    staging`, or `remote{}` in `.ever/dev.yml`. Default: nothing is remote.
14. **A dev session.** `devlink.sessions.create { project, environment, resource, bindings[], access: read |
    read-write }` checks the caller's rights on each bound resource, pushes a **dev grant** to that environment's
    gateways (`bindings.apply`, additive `dev_grants[]`) and returns a token (ES256, audience `ever-bindings-dev`, 12
    h). The gateway serves only the listed bindings, refuses writes on `read` (`403 dev_read_only`), applies 20 % of
    the store's rate limit and counts usage as `dev:<account>`; close or expiry removes the grant within 30 s.
15. **The path** is a forward session to the remote gateway's port (H47's `net` session where `connectivity` is
    installed, else H18's `forward`); databases use H18's ephemeral credentials. No data rides the node link.
16. **Refused, by name:** a remote binding into a protected environment, unless project setting
    `devlink.protected_read` (an owner's, audited) allows `read`; `read-write` there, always; `queue` consume,
    `workflow`, `email`, `sandbox` anywhere; an agent principal without class `exec` (H52); an untrusted preview.
17. **Variables and secrets.** Plain values come from `variables.resolve` (H09) for the linked resource in
    `development` (or `--env`). Secret values come from a **development lease** (`secrets.dev_lease`, added to H09):
    permission `secrets:develop`, one resource and environment, 12 h, audited by name; never for a variable marked
    `dev: false` or for an agent; on a protected environment only when an `ActionApprovals` rule allows it. Values
    stay in memory: only `ever-one env pull [--include-secrets]` writes them (mode 0600, refused on a Git-tracked
    path, audited `to_disk`). `ever-one dev exec -- <cmd>` runs a command with the same values.

### 3.5 Tunnel, logs, reload, offline, platforms

| # | Decision |
|---|---|
| 18 | **The development tunnel.** `ever-one dev --tunnel` (or `ever-one tunnel <port>`) creates `dvt_…` on host `<resource>-dev-<handle6>-<project>.<nonprod zone>` (H06 decision 12's shape; reserved 30 days so a webhook URL survives restarts). The CLI dials out to a relay with a tunnel token: H47's relay nodes (`tls: relay`) where installed, else H06 decision 17's relay; a self-hosted install uses its own relay and zone. HTTP and WebSocket only. |
| 19 | **Protected by default (H41):** the host is created with policy `sso`; `--public-path <glob>` adds `exempt_paths[]`; `--public` opens it (audited; class `exposure` for agents); bypass tokens and share links work as on previews. |
| 20 | **Tunnel limits:** 8 h idle, 24 h per session, 100 requests/s, 1 GiB a day; bytes on a relay Ever runs are `EgressBytes` at cost. `ever-one tunnel replay <n>` resends one of the last 100 requests. |
| 21 | **Logs.** `--tail <environment>` interleaves H16's tail of the remote resource with local output; `--share-logs` streams local lines to the session's console page (source `dev`, kept 24 h). |
| 22 | **Hot reload.** A watcher (the `ignore` crate, every 250 ms) rebuilds a changed unit with H11's `function` strategy and swaps the generation; framework apps reload through their own development server; host processes restart on `dev.restart_on[]` globs; a project-file change re-plans the local set. |
| 23 | **Offline** work: the runtime, local engines, pulled containers, presets, `output validate`, `docs search`, `plan --offline` (schema only); `--offline` reads values from `env_file`. **Online only:** the first runtime download, variables and leases (plain values of the last session are cached, secrets never), remote bindings, the tunnel, log tail. **Platforms:** Linux x86_64 and aarch64 (glibc ≥ 2.31, and the static build), macOS 13+ on both architectures, Windows 10+ x86_64 (Windows on ARM runs driver `node`). |

### 3.6 Configuration as code

24. **One file name: `ever.yml`.** One reads its top-level key `one:`, an App manifest v2 document (H01 decision 18)
    written as YAML: same schema and validator. A Zero project's other keys stay the framework's; an `app` project's
    file holds only `one:`. `ever-app.json` stays the JSON spelling (v1 fleet manifests render byte-for-byte); both in
    one directory is a blocker. Manifest v2 stays canonical (H37 Q-H37-8).
25. **What it holds:** resources of every kind, `stores[]`, `functions[]`, bindings, variables (names, plain values,
    references, generators; a secret is a name with `secret: true`), domains, jobs, and one **section** per plugin
    registered in slot `ConfigSections` (H12, H38, H40, H41, H49). `one.environments.<name>` is a JSON merge patch
    (RFC 7386) per resource name; a plan shows resolved values per environment (H01 decision 8: no templating).
26. **A plan is a change set.** `configsync.plan { project, environment, file | repository + commit }` validates,
    diffs against live state and writes a change set (H52 decision 13) with origin `file`, one op per change and each
    touched object's base generation. Plain values are redacted unless `--show-values`; secrets never appear.
    `ever-one plan [--out plan.json] [--exit-code]` returns 10 on changes (2 is "usage", H36 decision 25).
27. **Apply** is `changesets.apply` (H52 decision 16): `apply --plan plan.json` applies exactly that set, ends `stale`
    when a base moved, and uses the plan hash as idempotency key. It replaces H36 decision 29's `apply -f`.
28. **Deletes and ownership.** A binding labels what it creates or adopts `ever.managed-by=file:<cfb>`. Objects the
    file lacks are deleted only with `--prune` (data-bearing kinds also `--prune-data`) and only when that binding
    owns them, so several repositories can own slices of one project. Another writer's object needs `--adopt`.
29. **File bindings:** `{ project, connection (H08), repository, branch, path, environments{branch → environment},
    mode, on_pull_request: off | plan, on_merge: off | plan | apply }`. `plan` comments the plan on each pull request
    touching the path (H12's `upsert_pr_comment`; never an untrusted one); `apply` applies the merge commit's plan.
30. **Single-writer rule per binding:**

    | `mode` | Live state follows | A console or API edit of an owned object |
    |---|---|---|
    | `export` | the console | applies; the file changes only by `ever-one config pull` |
    | `two-way` (default for `app` projects) | both | applies at once and is written back by pull request (decision 32) |
    | `file-first` | the file | becomes a pull request and applies on merge (`apply_mode: on_merge`); operational actions (decision 37) stay immediate |

31. **Drift.** `configsync.drift` (every 15 minutes and on the project's `resources` events) compares the branch head
    with live state: `in_sync`, `ahead`, `drifted`. `drifted` raises `config.file_drifted` with the diff; nothing reverts.
32. **Round trip.** `configsync.writeback` patches only the `one:` block at the branch head through `registry::Node`
    and `merge` (key order and unknown keys kept, other bytes untouched), commits as the acting person to
    `ever/config-<id>` and opens or updates the binding's one pull request (H08's `vcs` write methods). A comment it
    cannot keep is listed in the pull request. `ever-one config pull` writes the file from live state.

### 3.7 Installation-wide Git sync

| # | Decision |
|---|---|
| 33 | **A sync** (`isy_…`): `{ scope: installation \| workspace, connection, repository, branch, path, selector, mode: confirm \| auto, prune: false }`. The folder holds one document per object of a `kind` registered in `ConfigSections`: `Project` (a project file), `Target`, `ServerGroup`, `VariableGroup`, `NotificationRule`, `Schedule`, `RoleBinding`, `BackupPolicy`. No field holds a credential. |
| 34 | **Plan, diff, confirm.** `configsync.sync` (push webhook, and every 5 minutes) plans the folder as one change set (origin `sync`), shown as the pending diff. `confirm` waits for `configsync.syncs.apply`; `auto` applies ops of H52's `open` classes and holds the rest. Selectors let several repositories own disjoint slices. |
| 35 | **Commit-back and seams.** A synced object is `file-first`: its console form ends in "Open pull request". H07's GitOps mode *writes* rendered manifests, a sync *reads* declarations (same repository, different folders). H36's provider is a third writer (`ever.managed-by=iac`); no writer takes another's object without `--adopt`. |

### 3.8 Staged changes in the console

| # | Decision |
|---|---|
| 36 | **Staging per environment:** `staging: off \| on (default for app projects) \| required`. With `on` the console sends `Ever-Stage: draft`; with `required` every person's API call stages. `invoke` asks slot `Staging`: a stageable action is planned (`Action::plan`), appended to the person's draft for that environment (H52's object, origin `person`) and answers `202 { change_set, op, diff }`. |
| 37 | **Stageable** (`Action::staging()`, a new default method) = a plan with a structured before and after of stored configuration. **Always immediate:** stop, start, restart, rollback, cancel, wake, sleep, pause, resume, `traffic.rollback`, attack mode, job runs, terminal and debug sessions, approvals, the kill switch, credential issuance, anything a deploy token calls. `ever-one surfaces matrix` lists each action's answer. |
| 38 | **The diff view** (`PlanPreview`, H25): ops by resource, before and after per field, secrets as "changed", the redeploys the set causes, H03's warnings. An op can be dropped; the draft can be renamed or discarded. |
| 39 | **Apply once.** `changesets.apply` re-checks bases (a moved object makes the set `stale`; "Rebase" re-plans it), runs the ops, then starts one `deployments.deploy_environment` for the affected resources (H10 decision 6; `deploy: none` skips it). A person's own set needs no approver unless `ActionApprovals` names `changesets.apply`. |
| 40 | **Undo.** `changesets.undo` plans the stored `undo` of each reversible op in reverse as a new set: applied at once when it is the environment's last applied set and no base moved, else opened as a draft. Irreversible ops are listed "not undone"; releases return through H10's rollback, never a rebuild. |
| 41 | **Who changed what.** Applied sets (author, origin, title, ops, diffs, deployments started) are the change history: `changesets.list { status: applied }` feeds the Changes tab, H25's Activity and H57's feed. |

### 3.9 Deploy buttons and claimable deployments

| # | Decision |
|---|---|
| 42 | **A button is a URL:** `<console>/deploy?template=<catalog id>` or `?repo=<git URL>&ref=&path=`, plus `name`, `env=KEY,…` (names to ask for) and `defaults[KEY]=` (plain values, shown as "from the link"); never a secret. `ever-one button create` prints it with a Markdown badge. The definition is the repository's own `ever.yml`. |
| 43 | **The flow:** sign in or up → workspace, name and target → the **import plan** (H37 source `git`, or H22's `catalog.deploy` plan: resources, stores, generated values, findings, publisher host and commit) → confirm → first deploy from the public address at the pinned commit. "Clone to my account" appears when the H08 connection can create repositories (`create_repository_from`, additive). |
| 44 | **A claimable deployment** is a temporary workspace: `POST /v1/claims` (no account) answers `{ workspace, deploy_token, url, claim_url, expires_at }`; the token deploys and reads there only. `ever-one deploy --temporary [--prebuilt <dir>]` uses it when no context exists (refused when `CI` is set). |
| 45 | **Limits and abuse controls.** Kinds `static`, `site`, `function` from a **prebuilt** output only (H42 decision 17): no build, container, outbound network, custom domain, mail or tunnel; assets ≤ 100 MiB, bundle ≤ 10 MiB, 10 requests/s, 1 GiB egress; hosts on the sandbox zone (H45 Q-H45-2) with `noindex`. Creation needs a solved client puzzle (`/v1/claims/challenge`, SHA-256) and passes 3 per address an hour, 30 per /24 or /48 a day, 1,000 live; staff revoke with `claims.revoke`. **Off by default on a self-hosted install**; free capacity is "Ever cloud only". |
| 46 | **Claim and expiry.** The claim link holds a one-time token (stored hashed); the signed-in person who opens it becomes owner, `temporary_until` clears, the deploy token is revoked and plan limits apply. Unclaimed after 72 h (1–168): resources stop, the workspace is tombstoned and purged 7 days later. |

### 3.10 Importers and migration

47. **Readers are written per format on H37's pipeline** (findings, key-path accounting, mapping overrides, dry run);
    a module may carry the name of the file its format uses:

    | What the format describes | Maps to |
    |---|---|
    | a declarative service file with a `services:` list and a `databases:` list (H37's `blueprint`, completed: preview block, autoscaling, disks, static sites, allow-lists) | resources, H14, H12 and H49 settings, H38, H13, H41 |
    | a process file plus an app descriptor (H37's, completed: per-environment overrides, the pre-destroy script, pipeline stages) | H12 settings, an H49 lifecycle hook, environments and a flow template |
    | an app spec with components (services, workers, jobs bound to deploy phases, static sites, functions, databases, ingress rules, alerts) | resources, H10 commands, H49 hooks, H06 routes, H16 rules |
    | a machine app file in TOML (HTTP service with automatic stop and start, processes, mounts, release command, checks) | `app`, H38 sleep, H13, H10, probes |
    | a per-service build-and-deploy file (builder, commands, health check, restart policy, cron, per-environment overrides) | `app` or `job`, H11, H10, H19 |
    | a site project file (rewrites, redirects, headers, crons) and a static-site build file in TOML (build command, publish directory, per-context overrides) | `site`, H42 output keys, H19 or H43 schedules |
    | a function project file with bindings (key-value namespaces, buckets, queues, crons, a compatibility date) | `function`, H44 stores and bindings, H42's date |
    | a container-service document in the Kubernetes API shape with scale bounds and concurrency | H37's `kubernetes` reader, H38 |
    | the JSON a self-hosted platform's API returns for applications, stacks, databases and variables | two H37 mapping profiles |

48. **Pull on the client.** `ever-one migrate pull --profile <name> --url <api> --token-stdin` calls the other
    platform's API from the user's machine, following the profile's `fetch[]` list (data, never code), and uploads the
    JSON to `imports.create`. The token never reaches One (H37 Q-H37-7 holds).
49. **Bundle preview.** A bundle import (H37 decision 21) shows before apply: what will be created, **what was not
    transferred**, name collisions with a rename map, and routes imported **disabled** (a conflicting or gated
    domain); jobs arrive suspended. `--passphrase` adds an age scrypt recipient. The bundle's `config` root gains
    flows, lifecycle hooks, gates, preview settings, protection policies and schedules (additive keys).
50. **Adoption without a restart.** `imports.scan_node` reads H37's host inventory through an attached node's agent
    (`inventory.scan`, additive). Chosen containers and Compose projects become resources marked `adopted`, mapped by
    H37 decision 22's alias map: status, logs and terminal work at once, nothing restarts, and the first deploy
    replaces the containers on their adopted volumes (H13).
51. **The migration checklist** (`ckl_…`, in `imports`) is generated from an import's report: variables to set, data
    jobs and sizes, DNS records, webhook and sign-in redirect URLs found in values, jobs to disable at the source,
    cut-over order, rollback step; each item is `manual` or checked by One. Each format's docs guide takes its
    mapping table from the reader's key-path table.

### 3.11 Docs for AI agents

| # | Decision |
|---|---|
| 52 | **Index and twins.** `/llms.txt` (and `/.well-known/llms.txt`) lists every page by section with its `.md` address; `/llms-full.txt` is cut per section at 2 MiB. A docs URL plus `.md`, or `Accept: text/markdown`, returns plain Markdown; `/docs/index.json` holds path, title, section, summary and the actions a page names. |
| 53 | **One build, two hosts.** `apps/docs` emits the site, twins, index and a BM25 search index (≤ 5 MiB). Plugin `docs` embeds that bundle and serves `/docs/*`, `/llms.txt` and `GET /v1/docs/search` on the installation's own host, so a self-hosted or air-gapped install documents the version it runs (this implements H36 decision 33). |
| 54 | **For the agent.** Each page has "Copy as prompt" (the twin, installation URL and version). `/docs/agents.md` is the playbook: device sign-in, `/mcp`, plan before apply, claimable deploys. Tools `docs__search`, `docs__read` are read-only; docs text is data (constitution IX). `ever-one docs search\|show\|open` works offline (`--remote`: One). |
| 55 | **Skills.** `packages/skills/` holds folders in the open skills format (`SKILL.md` plus files): `deploy`, `debug`, `config`, `migrate`, `dev`. `ever-one skills list\|install [--tool \| --dir]\|update\|remove`; `ever-one agent setup` shows, then writes, the tool-server entry for each coding tool it detects. CI fails on a skill naming a command the catalogue lacks. |

### 3.12 CLI ergonomics

| # | Decision |
|---|---|
| 56 | **`init`** detects the framework with H42's presets on the local tree, asks for the databases and stores it wants, writes the `one:` block, prints the plan and, when signed in, creates and links the project (`--yes` accepts the defaults). |
| 57 | **JSON everywhere.** Every command honours `--output json` (`--json`), streams NDJSON and never prompts or colours without a terminal; a test runs each catalogue command with `--json`. Completion gains dynamic values (resources, environments) and `ever-one completion install`. |
| 58 | **`link`** writes untracked `.ever/link.json` (context, workspace, project, environment, resource). Precedence: flags, `ONE_*` variables, the link, a Zero project's `ever.yml` `link:`. |
| 59 | **`status`** prints the linked project (resources and phases, releases, running deployments, drift, open change sets, dev sessions); **`open [resource \| deployment \| docs]`** opens `console_url` from `ObjectResolvers`. Both are H36's curated aliases, defined here. |
| 60 | **Idempotency.** The CLI sends one `Idempotency-Key` per invocation and reuses it across its retries; a replay during the first request answers `409 idempotency_in_progress` with `Retry-After` (added to H36 decision 8). |
| 61 | **`doctor`** checks context, clock, API and relay reachability, the engine, the runtime binary and the link. **`ever-one support bundle [--project] [--resource] [--since 24h]`** starts `diag.bundle`: collectors from slot `DiagCollectors` (versions, program timelines, events, logs; node parts through `support.collect`, additive in H04), H09's `redact` over every file, a spec 019 archive kept 7 days behind a signed URL. Nothing is sent to Ever. |

### 3.13 Limits, events, audit

| # | Decision |
|---|---|
| 62 | **Limits** (`Quotas`; Hobby / Pro / Enterprise): dev sessions per person 2 / 5 / 20; tunnels 1 / 3 / 10; file bindings per project 1 / 5 / 20; syncs 0 / 2 / 20; drafts per person 5 / 20 / 100; bundles a day 2 / 10 / 50. No new meter: sessions are free, relay bytes are `EgressBytes` at cost, temporary deployments are unbilled and capped. |
| 63 | **Events (H17) and audit:** `config.plan_ready\|file_drifted\|writeback_opened`, `sync.pending\|applied\|failed`, `dev.session_opened` (`security` on a protected environment), `dev.tunnel_opened\|made_public`, `claim.created\|claimed\|expired`, `diag.bundle_ready`. Sessions, leases, tunnels, applies, undos, claims and bundles each write an audit row. |

### 3.14 Surfaces (constitution IX)

64. **Actions:** `devlink.sessions.create|list|get|close`, `devlink.tunnels.create|list|update|close`,
    `secrets.dev_lease`; `configsync.plan|drift|pull|writeback`, `configsync.bindings.*`, `configsync.syncs.*` (with
    `plan`, `apply`); `changesets.undo|rebase|discard`; `claims.create|get|claim|revoke|list`;
    `imports.scan_node|checklist_get|check`; `docs.search|read`; `diag.bundles.create|get|list|delete`. **REST**
    under `/v1/devlink`, `/v1/configsync`, `/v1/claims`, `/v1/docs`, `/v1/diag` and the grown `/v1/changesets`,
    `/v1/imports`. **CLI:** `ever-one dev [serve|exec|test|reset|seed|export|import|run-job]`, `tunnel`, `env pull`,
    `plan`, `apply`, `config pull|bind|drift`, `sync …`, `changes list|show|apply|undo|discard`, `button create`,
    `deploy --temporary`, `claim`, `migrate pull`, `init`, `link`, `status`, `open`, `docs …`, `skills …`, `agent
    setup`, `doctor`, `support bundle`. **MCP** tools for each action (`destructiveHint` on apply, undo, prune).
    **Permissions:** `devlink:read|use|manage`, `secrets:develop`, `configsync:read|write|manage`, `claims:manage`,
    `diag:read|create`; change sets keep H52's. **Topics** `devlink:` and `configsync:<workspace>`.
65. **Console:** the staged-changes bar and review page (`packages/plugins/changesets`); a Configuration page per
    project (binding, mode, drift, pending plan) and a Sync page for admins (`configsync`); Dev sessions and tunnels
    (`devlink`); the button review and claim pages (`claims`); bundle preview and the checklist on the import
    screens. Each page shows the equivalent command (`CopyAsCli`) and says "as of {time}" with the stream down.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/dev-runtime` | T2 | new: supervisor, `DevRuntime` RPC server, watcher, local gateway launcher, port map, remote forwarder, tunnel client |
| `crates/binding-gateway` (H44) | T2 | mode `dev`; `sqlite` engines (feature `dev`) on H44's existing engine traits and suites; `dev_grants[]` and audience `ever-bindings-dev` |
| `crates/contracts/configsync` | T1 | new: slot `ConfigSections` (`Section { key, scope, schema, read, plan }`), `FileDoc`, a fake section |
| `crates/plugin-api` | T1 | `Action::staging()` (default derived); slots `Staging`, `DiagCollectors` |
| `crates/registry` | T1 | `Node::splice_block(key)`: re-emit one top-level block, other bytes untouched |
| `crates/plugins/{devlink,configsync,claims,docs,diag}` | T4 | new plugins (decision 1) |
| `crates/plugins/changesets` (H52) | T4 | origins `person`, `file`, `sync`; drafts per person and environment; `undo`, `rebase`; `apply_mode: on_merge`; the group deploy |
| `crates/plugins/imports`, `crates/formats` (H37) | T4 / T2 | decision 47's readers, profiles with `fetch[]`, `scan_node`, bundle preview, checklists |
| `crates/plugins/secrets` (H09) | T4 | `secrets.dev_lease`, `secrets:develop`, variable flag `dev` |
| `crates/one-cli` | T2 | feature `dev`; decision 64's commands; `agent_tools.json`; dynamic completion |
| `apps/docs`, `packages/skills`, `packages/dev-ui` | — | twins, index, search index; skills; the dev page |
| `packages/plugins/{devlink,configsync,claims,changesets}` | — | decision 65 |

## 5. Surfaces

See decisions 64 and 65. Every mutating page ends in the same change-set review as an agent's edit.

## 6. Acceptance criteria

- **A-H48-1** Additive: with the five plugins off, boot is green and existing tests pass; `Action::staging()` and slot
  `Staging` change nothing without a provider (control: a staged call with the provider on).
- **A-H48-2** One function fixture (handler, key-value, blob, queue produce) answers byte-identically in `ever-one
  dev` and on `node-sandbox`, on Linux, macOS and Windows runners.
- **A-H48-3** Each `sqlite` engine passes its H44 contract suite and the local gateway the data-API suite (declared
  `skips` only); the `DevRuntime` RPC serves, reloads a changed module within 1 s and disposes, on both drivers.
- **A-H48-4** Remote bindings: a `read` session reads and is refused a write; a protected environment is refused
  without the setting and never gets `read-write`; `queue` consume, `workflow`, `email` are refused; close ends
  access within 30 s (control: an open session passes).
- **A-H48-5** A lease returns values only with `secrets:develop`, never for `dev: false` or an agent, and audits
  names only (a planted value is absent from logs, audit and `.ever/dev/`); only `env pull --include-secrets` writes a
  secret to disk; a Git-tracked path is refused.
- **A-H48-6** A tunnel host reaches a local port through the relay: anonymous → sign-in, an exempt path passes,
  `--public` is audited, decision 20's limits hold, the host is the same after a restart.
- **A-H48-7** `ever.yml` `one:` and the equal `ever-app.json` give the same plan; both present is a blocker; v1 fleet
  manifests render byte-for-byte.
- **A-H48-8** A plan equals what apply changes (property test over mutated files); a saved plan is `stale` after a
  touched object moves; applied twice it changes nothing the second time; `--exit-code` is 10 or 0.
- **A-H48-9** Prune deletes only owned objects and only with the flags; another writer's object needs `--adopt`;
  each cell of decision 30's table holds; operational actions stay immediate in `file-first`.
- **A-H48-10** Write-back changes only the lines of changed keys (golden files with comments and unknown keys); pull
  then plan is empty; drift states are right for file-ahead, live-ahead and both, and nothing reverts.
- **A-H48-11** A sync plans a folder of every kind, waits in `confirm`, applies `open` ops and holds guarded ones in
  `auto`; disjoint selectors never touch each other's objects; no field accepts a secret.
- **A-H48-12** Staging: five edits make one draft and no state change; apply runs them in order and starts one group
  deploy; a moved base is `stale` and "Rebase" recovers; undo restores the specs without a build; every action on
  decision 37's immediate list runs at once under `required`.
- **A-H48-13** Claims: no puzzle or a passed limit → refused; a temporary workspace cannot build, run a container,
  reach the network or add a domain (each refused by name); claim makes the caller owner and revokes the token;
  expiry stops and tombstones (fake clock); off on a fresh self-hosted install.
- **A-H48-14** Each reader of decision 47 maps or reports every key path of its corpus; the fixture deploys on `workload-fake`.
- **A-H48-15** `migrate pull` sends the token only to the named host (recorded requests); bundle preview lists
  untransferred items and disables conflicting routes; adoption restarts no container (start times unchanged).
- **A-H48-16** Every docs page has a Markdown twin listed in `/llms.txt`; `docs search` finds the expected page for
  50 fixture queries offline; a self-hosted install serves its own version; skills name only existing commands.
- **A-H48-17** Every catalogue command emits valid JSON; an in-flight replay answers `409 idempotency_in_progress`; a
  support bundle holds no planted secret (control: raw collector output does).
- **A-H48-18** Every action answers on REST, CLI and MCP (surface-parity test).

## 8. Not in this spec

The runtime and its limits (H43); the data API, engines and app SDK (H44); the build-output contract, presets and
the development plugin (H42); change sets, approval and agent policy (H52); H37's readers and bundle format; the IaC
provider (H36); GitOps render (H07); developer access to private networks (H47 `net up`); replacing a remote workload
with a local one (later, on H18 and H49); a simulated multi-node pool (H26); the activity feed (H57); templates (H22).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H48-1 | The single file name | `ever.yml` with a `one:` block (manifest v2 as YAML); `ever-app.json` stays valid; no third name. |
| Q-H48-2 | Default binding mode for `app` projects (the database is canonical, Q-H01-1) | `two-way`; `file-first` is opt-in. |
| Q-H48-3 | Staging by default | On for `app` projects in the console; the API stages only under `required`; Zero projects off. |
| Q-H48-4 | Binding production resources remotely | Refused; an owner may allow `read`; `read-write` never. |
| Q-H48-5 | Leasing production secrets to a laptop | Only through an H23 approval rule; none exists by default. |
| Q-H48-6 | SQLite in a product path, next to constitution VII | Allowed in the CLI's `dev` feature only; never in the server or in One's tests. |
| Q-H48-7 | Anonymous temporary deployments | On for Ever cloud (prebuilt static and function kinds, 72 h); off on self-hosted installs. |
| Q-H48-8 | Comments inside the `one:` block on write-back | Kept on unchanged entries; a dropped comment is listed in the pull request. |
| Q-H48-9 | File watching by OS events or by polling | Polling at 250 ms; an event watcher only if its licence passes `cargo deny`. |
| Q-H48-10 | Deletes by a sync in `auto` mode | None: `prune` is off and a delete always waits for a person. |
| Q-H48-11 | Home of the support bundle | Plugin `diag` here (the command is ours); H35's installer calls the same action. |

## 10. Constitution check

I (five plugins; `ConfigSections`, `Staging`, `DiagCollectors` are slots with fakes; local engines are third
providers of H44's contracts; no sibling edges) ✓ · II (`rusqlite` MIT with public-domain SQLite; the runtime stays
an operated binary) ✓ · III (the file holds names, never secret values; write-back is an attributed, reviewable,
read-merge commit; leases are audited) ✓ · IV (the outbox; a draft changes no state) ✓ · V (plan of a 200-resource
file ≤ 2 s; docs search ≤ 50 ms) ✓ · VI ✓ · VII (a control for every refusal; One's tests stay on Postgres) ✓ · VIII
(self-hosted throughout; decision 45 optional and off there) ✓ · IX (decisions 64–65; docs and imports are data) ✓ ·
X (`0 dev` and Zero's `ever.yml` keys untouched) ✓ · XII (guides generated from readers) ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | What is added (additive, with defaults) |
|---|---|
| H52 | change-set origins `person`, `file`, `sync`; a draft per person and environment; `changesets.undo\|rebase\|discard`; `apply_mode: on_merge`; a person's own set applies without another approver unless `ActionApprovals` says otherwise |
| `plugin-api`, H36 | `Action::staging()`, slots `Staging`, `DiagCollectors`; matrix column `staging`; `409 idempotency_in_progress`; `ever-one apply` plans and applies a change set; the provider sets `ever.managed-by=iac`; `status` and `open` defined |
| H01 | manifest v2 keys `environments.<name>` (merge patch), `dev { command, container, seed, restart_on }`, section keys from `ConfigSections`; environment setting `staging`; system label `ever.managed-by` |
| H09 | `secrets.dev_lease`, permission `secrets:develop`, variable flag `dev` (default true) |
| H44 | gateway mode `dev`, engines `sqlite`, `dev_grants[]` in `bindings.apply`, audience `ever-bindings-dev` |
| H42, H43, H11 | the `DevRuntime` wire of decision 6 and preset `dev { command, port }`; runtime archives per platform; the `function` strategy callable locally |
| H06, H47, H41 | tunnel endpoints with a dev tunnel token on a relay (`tls: relay`); the `…-dev-<handle6>-…` host; a protection policy created with a tunnel host |
| H18, H47 | forward and `net` sessions opened for a dev session carry its id and access mode |
| H37 | detection order grows by decision 47's formats; profiles gain `fetch[]`; `imports.scan_node`; bundle preview, passphrase recipient, new `config` keys; checklists |
| H04, H08, H12 | node commands `inventory.scan`, `support.collect`; `create_repository_from`; plan comments reuse `upsert_pr_comment` |
| H22, H25 | `catalog.deploy` returns a plan for the button review; a shell region for the staged-changes bar; `PlanPreview` renders change sets |
| tenancy, H24, H30 | workspace field `temporary_until` with decision 45's limits; decision 62's quotas; staff action `claims.revoke` |
| H07, H12, H38, H40, H41, H49 | each registers its section in `ConfigSections` |
