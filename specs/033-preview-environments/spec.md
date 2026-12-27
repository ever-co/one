# Spec H12: Preview environments — a full copy of the app for every pull request, safely

**Parents:** [H01](../022-resource-model/spec.md) (decision 6: preview is one environment with many refs),
[H06](../027-edge-domains-tls/spec.md) (decision 12: preview hosts), [H08](../029-sources/spec.md)
(`source.pull_request`, `source.ref_deleted`), [H09](../030-config-secrets/spec.md), [H10](../031-releases-deployments/spec.md)
(`DeployRequests`, release commands), [H11](../032-builds-registry/spec.md) (untrusted builds), H14 (database
engines), H15 (restore to a new resource), H29 (forks).

---

## 1. What this adds

Spec 012 gives Zero sites a URL per ref when someone deploys one explicitly. H12 generalises it: every resource kind
can have per-ref instances, a pull request (on any of the four Git hosts) can open a complete preview of a project —
apps, workers, static sites, a database copy or fork, seeded data — report its URL back on the pull request, and
disappear when the pull request closes, without ever giving untrusted code the project's secrets.

| Piece | Where |
|---|---|
| **The `previews` plugin**: preview groups per ref, settings per project, triggers, trust and approvals, lifetime, caps, pull-request feedback | new plugin `crates/plugins/previews`, schema `p_previews` |
| **Per-ref resource instances** of any kind (`ref_key` on resources) created from a template environment | `p_resources.resources.ref_key` (H01, additive) via the `Resources` slot |
| **Database modes per preview**: own database, own instance, copy, fork, shared | calls into H14, H15, H29 contracts |
| **Seed hooks** after migrations | H10 release commands on the instance |
| **Pull-request comments and commit statuses** on GitHub, GitLab, Bitbucket, Gitea/Forgejo | `VcsProvider::set_commit_status`, `upsert_pr_comment` (contract additions owned here) |
| **Fork and author safety**, approval per head commit, untrusted builds and runs | `previews` + H11 untrusted mode |
| **Cost caps**: active previews, sizes, monthly preview budget, sleep | `previews` |

## 2. User scenarios

1. **A pull request opens a preview (P1).** Project `shop` (template environment `staging`: `web`, `api`, `db`) has
   pull-request previews on. Pull request 42 from a branch of the same repository creates `web`, `api` with `ref_key =
   pr:42`, a new database on the preview environment's shared PostgreSQL instance, runs migrations and the seed, and
   comments the URLs `one-web-pr-42-shop.ever.app` and `one-api-pr-42-shop.ever.app` with a green commit status. *Test:* fakes for
   VCS, builder, target and database engine; one comment, statuses pending → success.
2. **A fork pull request (P1).** Pull request 43 comes from a fork: nothing is built; the comment says previews for
   forks need an approval. A maintainer approves in the console; the preview builds that head commit without any secret
   and with a read-only cache; a new push needs a new approval. *Test:* builder fake counts zero builds before approval;
   planted secrets never reach the build or the containers.
3. **Merge cleans up (P1).** Merging pull request 42 destroys its instances, the database and the routes within 5
   minutes; the host reservation stays, so reopening gets the same URL. *Test:* fake clock; orphan scan on the target is
   empty.
4. **GitLab, Bitbucket, Gitea (P1).** The same flow from a merge request and from pull requests on the other hosts.
   *Test:* H08 fixtures for each host; statuses and comments through each provider's fake.
5. **A Zero site keeps spec 012 (P1).** `0 deploy` of a ref produces `one-<project>-<ref>.ever.app` through `hosting`.
   *Test:* the existing `hosting_serves_one_preview_per_ref` e2e, unchanged.
6. **A CI-built image per pull request (P2).** CI pushes `pr-44` and calls the deploy hook with `image=<digest>` and
   `preview_ref=pr:44`; the preview uses that image. *Test:* hook → preview without a build.
7. **The cap (P2).** With `max_active: 5`, the sixth pull request gets status `limited` and a comment; it starts when
   one closes. *Test:* property test over open/close sequences.
8. **A copy of staging data (P2).** `db` is set to `copy` from `staging`: the preview restores the latest staging
   backup into a new instance and runs `sanitize` before the app starts. *Test:* H15 fake restore; `sanitize` ran
   first (ordering assertion).

## 3. Decisions

### 3.1 Model

1. **A new plugin `previews`** owns preview groups and settings and depends on no plugin: it creates instances through
   the `Resources` slot (H01), deploys through `DeployRequests` (H10), creates databases through the `database-engine`
   contract (H14), restores through H15's contract, forks through H29's, and talks to Git hosts through `VcsProviders`.
2. **Per-ref instances are resources.** `p_resources.resources` gains `ref_key TEXT NOT NULL DEFAULT ''`,
   `preview_of` (the template resource) and `expires_at`; the unique name index becomes `(environment_id, name,
   ref_key)` (an expand migration H01 decision 6 foresaw). An instance lives in the project's `preview` environment, is
   a normal resource of its kind (builds, releases, logs, terminal, metrics all work), and is created and removed only
   by `previews`.
3. **A preview group** `p_previews.previews (id prv_…, workspace_id, project_id, ref_key, origin pr|branch|manual,
   host, repo, number, head_sha, head_ref, trust trusted|untrusted, approved_sha, status pending_approval|creating|
   ready|failed|limited|sleeping|destroying|destroyed, comment_ref, created_at, last_deployed_at, expires_at,
   destroyed_at)` with members `(preview_id, template_resource_id, instance_resource_id, database_mode)`.
4. **The template environment** is a project setting (`previews.template`, default `staging` when it exists, else
   `development`, else `production`). Every resource of it with `preview.enabled` (default on for `app`, `static`,
   `stack`, `zero-site`; per mode for `database`, decision 15; off for `job` and `service` unless set) gets an
   instance. The instance copies the template's spec, takes the preview environment's default placement (else the
   template's target), the caps of decision 21, and H09 variables of the `preview` environment plus per-ref values
   (`${{ preview.ref }}`, `${{ preview.number }}`).
5. **References inside a preview** (`${{ api.internal_url }}`) resolve to the same-ref sibling, else to the preview
   environment's base resource of that name (`ref_key = ''`, e.g. a shared cache), else fail. They never reach the
   template environment unless the referenced template resource sets `preview.share: true` (read-only shared
   services), never when the template is `production`. Each ref gets its own network (`ever-<project>-preview-<ref8>`,
   H05 naming), so previews cannot reach each other.

### 3.2 Triggers

6. **Pull requests** (`source.pull_request`, H08) on GitHub, GitLab, Bitbucket, Gitea/Forgejo: `opened`, `reopened`,
   `updated` → create or update; `closed`, `merged` → destroy; `labeled`/`unlabeled` → re-check the filter.
   Settings: `previews.pull_requests` (`off` default, `on`), `labels[]` (only pull requests carrying one), `skip_drafts`
   (true), `base_branches[]` (default the branch the template resources are bound to). Off by default keeps spec 012's
   "explicit previews only" for every project that does not opt in.
7. **Branch previews** `previews.branches: ["feature/*"]` create `branch:<name>` previews on push and destroy them on
   `source.ref_deleted`.
8. **Explicit previews:** `previews.create { ref }` (console, CLI, API, MCP) and H10's deploy hook with `preview_ref`
   (and `image` for CI-built images). Zero sites keep the spec 012 path (`0 deploy`, `hosting`) until H21 maps them;
   the per-ref host algorithm and reservations are shared.

### 3.3 Trust

9. **Trust per head commit:** `trusted` when the head repository is the base repository and the author's permission
   (H08 `author_permission`) is `write` or `admin`; `untrusted` otherwise (forks, read-only authors, unknown
   permission, bot accounts unless listed in `previews.trusted_bots`).
10. **Policy for untrusted** `previews.untrusted`: `off` (default; a comment explains), `approve` (status
    `pending_approval`; a member with `previews:approve` approves in the console, or an account with `write`
    permission comments `/ever preview`, verified through the provider; the approval binds to that head SHA only),
    `build-without-secrets` (builds automatically under decision 11).
11. **What untrusted code gets:** no build secrets and no runtime secrets (secret variables are left out; a required
    secret fails the preview by name), a read-only cache and no cache export (H11 decision 17), only builders that are
    isolated per workspace (Ever-managed builders, or BYO builders labelled `ever.untrusted-builds=true`; never the
    target-fallback), only `database` or `instance` databases with seeds (never copies or forks of real data), no deploy
    hook, platform access protection forced on.
12. **Pull-request metadata is data.** Titles, branch names, labels and author names are never placed in commands,
    build arguments, file names or unescaped HTML; hosts use the sanitised label of spec 012.

### 3.4 Domains and access

13. **Hosts** follow H06 decision 12 for hosting resources — `<resource>-<ref>-<project>.<nonprod zone>`
    (`ever.app` with the prefix `one-` on the hosted installation) — built with spec 012's algorithm (`dns_label`, forced suffix, hash
    shortening, one label under the zone so the wildcard certificate covers it, five attempts, reservation kept).
    Zero sites keep `one-<project>-<ref>.ever.app`. A project may set `previews.domain: "{resource}-{ref}.preview.acme.com"`
    over a verified wildcard pool domain (H06 decision 13, DNS-01 certificate); spec 012's "custom domains stay
    production-only" holds for Zero sites.
14. **Access** `previews.access: platform (default) | basic | public` maps to H06 route `auth`; the template's
    `public_paths` (webhook receivers) stay anonymous. External reviewers need `basic` or `public`, chosen by an admin.

### 3.5 Databases

15. **Modes** (per database resource of the template, `preview.database`):
    - `database` (default when the preview environment has a base instance of the same engine): a new database and
      role on that instance (H14), dropped on cleanup;
    - `instance` (default otherwise): a new small instance per preview (H14);
    - `copy`: a new instance restored from the source's latest backup or an on-demand dump (H15 restore to a new
      resource), any engine H15 supports;
    - `fork`: a copy-on-write or point-in-time fork (H29) where the engine and target support it, else `copy`;
    - `shared`: the template database itself; only for a non-production template, set explicitly, shown as a warning.
16. **Production data is guarded:** `copy` or `fork` from `production` or any protected environment needs
    `previews.allow_production_data: true` (set by an owner, audited) **and** a `sanitize` command, which runs on the
    copy before any app process starts. Sources larger than `previews.copy_max_gib` (20) fall back to `instance` with a
    note in the comment.
17. **Preview data is disposable:** preview database instances are created with `disposable: true`, so H01 decision
    11's export-before-destroy does not apply to them (recorded on the resource, audited at creation).

### 3.6 Seeds

18. **Seed hook** `previews.seed { command[], process, when: created (default) | every_deploy, timeout_seconds (900),
    data: none | repo_file (path) | object (storage key) }` runs as an H10 release command (`post`, `first` or `every`)
    on the preview instance after migrations; a failure marks the preview `failed` with the command's last 20 log lines
    on the preview page (not in the pull-request comment).

### 3.7 Pull-request feedback

19. **Contract additions** (`crates/contracts/vcs`, defaults `Unsupported`): `set_commit_status(cx, repo, sha,
    context, state pending|success|failure|error, target_url, description)`, `upsert_pr_comment(cx, repo, number,
    marker, body) → comment_ref`, `report_deployment(cx, repo, sha, environment, state, url)` (GitHub Deployments,
    optional). Implemented by `vcs-github` (needs `statuses: write`, `pull_requests: write`), `vcs-gitlab` (commit
    status API, merge-request notes), `vcs-bitbucket` (build status, pull-request comment), `vcs-gitea` (commit status,
    issue comment). The same methods serve H10's optional deployment statuses (context `ever/deploy/<resource>`,
    setting `deploy.commit_status`, default off), so each host has one implementation.
20. **One comment per pull request per project** (marker `<!-- ever-preview:<project id> -->`), edited in place at most
    once per 30 s (coalesced): each instance's URL and status, the deployment page link, database mode, trust and
    approval state, expiry. Never a secret, a variable value or a log line. Commit status context
    `ever/preview/<project slug>`: `pending` at start, `success` with the main URL, `failure` with the deployment link.

### 3.8 Lifetime, cleanup, caps

21. **Caps:** `max_active` per project (5; up to 50); beyond it a preview is `limited` (comment) and starts when one
    ends. Instance size caps `previews.size { replicas: 1, cpu_millis: 500, memory_mib: 512 }` override the template.
    `previews.monthly_budget_usd` (optional) counts the period's preview machine time on Ever-managed capacity
    (usage `detail: preview:<ref>`); when reached, new previews are `limited` and running ones sleep. The workspace
    spend cap (H24) applies above all of this.
22. **Lifetime:** destroyed on pull-request close or merge (≤ 5 minutes), branch deletion, `idle_ttl` (7 days since the
    last deploy, spec 012's default), `max_age` (30 days from creation; `previews.extend` adds 30), or by a person.
    Optional `sleep_after_hours` stops processes (H10 `resources.stop`) without a deploy for that long; a deploy or
    "wake" starts them.
23. **Cleanup program** `previews.destroy`: routes → processes → databases and volumes (disposable) → resource rows
    (purged at once) → final comment "removed" and status → group `destroyed`; host reservations stay. A nightly sweep
    (04:00 UTC) asks each host for the state of open previews' pull requests and destroys those closed while webhooks
    were missed, and removes instances whose group is gone.

### 3.9 Surfaces (constitution IX)

24. **Actions:** `previews.list|get|create|destroy|approve|wake|extend|settings_get|settings_set`. REST
    `/v1/previews?project={p}`, `/v1/previews/settings?project={p}`, `/v1/previews/{id}[/approve|/destroy|/wake|
    /extend]`. CLI `ever-one previews list|create|destroy|approve|wake|extend`, `ever-one previews settings`. MCP tools.
    Permissions `previews:read`, `previews:manage`, `previews:approve`. Topic `previews:<workspace>` (`preview.created|
    ready|failed|limited|pending_approval|sleeping|destroyed`; fields `id, project_id, ref_key, status, trust,
    resources_count`).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/previews` | T4 | new: `p_previews`, settings, consumers, programs, caps, comments, actions |
| `crates/contracts/resources` | T1 | `Resources` slot `create_instance(template, ref_key, overrides)` / `remove_instance`; `ref_key` in resource types |
| `crates/plugins/resources` | T4 | `ref_key`, `preview_of`, `expires_at` columns and index (expand migration) |
| `crates/contracts/vcs` | T1 | `set_commit_status`, `upsert_pr_comment`, `report_deployment` |
| `crates/plugins/vcs-github`, `vcs-gitlab`, `vcs-bitbucket`, `vcs-gitea`, `vcs-fake` | T4 | implement the three methods |
| `crates/contracts/deploy` | T1 | `PreviewRef` reused; `preview_ref` in `DeployOptions` (H10) |
| `packages/plugins/previews` | — | project Previews page (list, status, trust, approve, extend, destroy), settings form, preview badge on resource pages |

## 5. Surfaces

See decision 24. The project page lists open previews with their pull request, trust state, URLs, database mode and
expiry; the settings form explains each default; every instance's resource page shows a "preview of …" banner.

## 6. Acceptance criteria

- **A-H12-1** Spec 012's per-ref preview tests and every Zero preview behaviour pass unchanged.
- **A-H12-2** Pull-request lifecycle on each of the four hosts (fixtures): open → ready with one comment and a
  success status; update → redeploy of changed instances only; close → destroyed within 5 minutes (fake clock), host
  reservation kept and reused on reopen.
- **A-H12-3** Untrusted with `off`: zero builds, explanatory comment; with `approve`: builds only the approved SHA; a
  new commit waits for a new approval; an approving comment from a read-only account is ignored.
- **A-H12-4** Untrusted builds and containers receive no secret (planted secrets absent in build log, layers and
  container environment), while a trusted pull request of the same project receives them (control).
- **A-H12-5** Untrusted previews never export cache and never get `copy`, `fork` or `shared` databases.
- **A-H12-6** Each database mode creates the expected objects on the H14/H15/H29 fakes; a production source is refused
  without the flag and `sanitize`; `sanitize` runs before any app process; oversize sources fall back to `instance`.
- **A-H12-7** Seeds run once with `created` and on every deploy with `every_deploy`; a failing seed marks the preview
  `failed` without exposing logs in the comment.
- **A-H12-8** 10,000 random refs produce valid, unique, ≤ 63-character labels; a reopened pull request gets its old host.
- **A-H12-9** References resolve to the same-ref sibling, then the preview base, and never to the template unless
  `preview.share` (control) and never to a production template.
- **A-H12-10** Caps: the sixth preview is `limited` and starts when one closes; sizes are clamped; a reached budget
  limits new previews and sleeps running ones.
- **A-H12-11** One comment per pull request after 20 updates; no secret, variable value or log line in it (planted
  values).
- **A-H12-12** Default access: anonymous requests are refused, members pass, `public_paths` stay anonymous.
- **A-H12-13** The nightly sweep destroys previews whose pull requests closed while webhooks were lost.
- **A-H12-14** Every action is reachable from REST, CLI and MCP.

## 8. Not in this spec

Database engines, backups and forks themselves (H14, H15, H29); traffic-based sleep (needs H16 edge metrics; later);
per-tenant previews of per-tenant apps (H20); preview builds' quotas and prices (H24); Zero site previews moving to
compute (H21).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H12-1 | Automatic pull-request previews | Off; a per-project opt-in. |
| Q-H12-2 | Untrusted (fork) pull requests | `off`; projects may choose `approve` or `build-without-secrets`. |
| Q-H12-3 | Lifetimes | 7 days idle (spec 012), 30 days maximum, extendable. |
| Q-H12-4 | Active previews per project | 5. |
| Q-H12-5 | Default database mode | A database on the preview base instance when one exists, else an instance; never real data by default. |
| Q-H12-6 | Custom preview domains | Allowed for hosting resources over a verified wildcard; Zero sites keep spec 012's rule (custom domains on production only). |
| Q-H12-7 | Default access to previews | Platform sign-in (workspace members); `basic` or `public` by an admin. |
| Q-H12-8 | Where previews of Ever-managed workloads run | The customer capacity, like production; never the fleet cluster. |

## 10. Constitution check

I (a plugin; hosts, engines, restores and forks through contracts with fakes) ✓ · II (no new third-party dependency)
✓ · III (previews are ordinary resources, exportable; preview data is declared disposable, audited) ✓ · IV (preview
states live, allow-listed) ✓ · V (per-ref lookups indexed) ✓ · VI ✓ · VII (fork safety tested with trusted
controls; planted secrets) ✓ · VIII ✓ · IX ✓ · X (Zero preview behaviour unchanged) ✓ · XII ✓ · XIII (D-H0) ✓.
