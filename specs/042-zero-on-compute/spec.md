# Spec H21: Zero on compute — Ever Zero sites as a resource kind on the general runtime

**Parents:** [H01](../022-resource-model/spec.md) (kind `zero-site`; decision 16: Zero renders are releases),
[H03](../024-compute-targets/spec.md) (target kind `zero-runtime`; Q-H03-1), [H02](../023-durable-programs/spec.md)
decision 17 ("hosting migrates when H21 touches it"), [H05](../026-node-runtime/spec.md),
[H06](../027-edge-domains-tls/spec.md), [H07](../028-kubernetes-targets/spec.md), [H13](../034-volumes-storage/spec.md),
H10 (promote, rollback), H12 (previews), [architecture](../hosting/01-target-architecture.md) §5.3 and §13.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The `zero-site` kind**: schema and `compile` to a workload per render tier, in one static registration both Zero plugins register | `crates/contracts/deploy::zero` (T1); registered by `hosting` and by `hosting-local` |
| **Render tiers** `native`, `opengap`, `flue`, `eve` read from the build result and mapped to processes and volumes | `p_hosting.renders.tier`, `p_hosting_local.renders.tier` |
| **`zero-runtime` targets** `zero-runtime:ever` (the `hosting` plugin) and `zero-runtime:local` (`hosting-local`): `WorkloadTarget` adapters over the existing code, objects unchanged | `hosting`, `hosting-local` |
| **Zero sites on nodes, pools and clusters** through H03's rollout, H05 and H07 | `hosting` + the adapters |
| **The deploy flow as a program** `hosting.deploy` (build → render → release → deliver) | `hosting` (H02 decision 17) |
| **Runtime calls** (`/__ever/*`, `/_ever/*`) through the target, never a public route | `deploy` contract `Runtimes::call`; optional `WorkloadTarget::http_call` |
| **`ever-one site`**: persistent state directories and the Eve sibling role | `crates/runner-agent/src/site.rs` |
| **Host reservations shared by every target**, so a moved site keeps its URL | `p_hosting.hosts` |

## 2. User scenarios

1. **Nothing changes for sites on `zero-runtime` targets (P1).** A Zero project deployed through `ever` keeps its host,
   objects, previews, reaper, re-points and meter. *Test:* the hosting, hosting-local, renderer-zero and deployments
   suites unchanged; the five objects of a seeded site are byte-equal before and after.
2. **A Zero site on a customer's server (P1).** A workspace places `production` of project `docs` on its node
   `fra-1`; `0 deploy` builds the render, One creates a release and rolls it out through the node adapter;
   `one-docs.ever.app` (or the custom domain) answers through the node's edge. *Test:* `node-sandbox` + `edge-sandbox`.
3. **Move a site between targets (P1).** `production` moves from a node to an attached cluster: the cluster starts the
   site, routes switch, the node's copy stops; the host does not change. *Test:* `kube-sandbox`; no window with both
   stopped.
4. **A Flue site keeps its state (P1).** A `flue` render's `.flue/` and `.workflow-data/` live on a volume and survive
   redeploys and restarts. *Test:* a marker written by the runtime survives two releases.
5. **An Eve site (P2).** An `eve` render runs as two processes: `site` (public) and `eve` (internal, health-gated on
   `/eve/v1`); a redeploy drains `eve` and an open session resumes. *Test:* fixture render with a session marker.
6. **Revalidate wherever the site runs (P1).** A content push makes `renderer-zero` revalidate a site on a node and one
   on a cluster through their targets; no `/__ever/` path is exposed publicly. *Test:* sandbox; route list check.
7. **A preview on a cluster (P2).** `0 deploy --preview feature/x` with the preview environment placed on a cluster
   serves `one-<project>-feature-x.ever.app` from its own objects and is removed after the quiet period, its host kept.

## 3. Decisions

### 3.1 The kind

1. **`zero-site` lives in `crates/contracts/deploy::zero`** (schema, `compile`, one `static KindRegistration`), so
   `hosting` and `hosting-local` register the same static; H01's `ResourceKinds` accepts an identical static twice and
   refuses a different registration for the same id (additive rule). Only those two plugins know render stores.
2. **One resource per project environment** (H01 decision 8); on `zero-runtime` targets preview refs stay
   sub-deployments keyed by `ref_key` (H01 decision 6, spec 012); on workload targets a ref is an H12 preview instance
   of kind `zero-site` (H12 decisions 3–4). A one-time program `hosting.backfill_resources` creates a `zero-site`
   resource (placed on its `zero-runtime` target) for every existing site environment, idempotent by name.
3. **Spec** (hosting choices only): `{ render_store: hosting | hosting-local, tier: auto | native | opengap | flue |
   eve (auto = the render's), replicas 1 (1–10), resources { cpu_millis 500, memory_mib 512 }, state { size_gib 1,
   class }, eve { mode: subprocess | attach, base_url_ref } }`. Placement and these fields are platform state (the
   framework never reads them), so nothing is written to the data repo; what the framework reads (`ever.yml`
   environments, secrets, sandbox, deploy target) stays Git-first.
4. **The render is in the release, never in the spec.** A deploy builds a render and creates a release whose workload
   names `render_id` and its store (H01 decision 16); promote and rollback move releases, never rebuild.

### 3.2 Render tiers → workloads

5. **The tier comes from the build result** (`0 build --json`: `layout`, `node`, and for Eve `eve.command` and
   `eve.port`), stored on the render row; One never re-detects a layout (constitution XIII). A result without `layout`
   is `native` (Q-H21-2).
6. **Mapping** (the Zero runtime matrix: native and OpenGap need no foreign process, Flue runs in-process, Eve needs a
   supervised sibling service):

   | Tier | Processes | Volumes | Replicas |
   |---|---|---|---|
   | `native`, `opengap` | `site`: the runner image by digest, args `site`, port `http` 3000, the route | disk `tmpfs` at `/site` (1 GiB) | 1 (BYO up to 10; HPA on Kubernetes) |
   | `flue` | `site` (in-process `@flue/runtime`, Node ≥ 22.19 in the runner image) | + `volume` `state` at `/state`; `EVER_SITE_STATE_DIRS=.flue,.workflow-data,.gitagent` | 1 unless `state` is `shared` (H13) |
   | `eve` (subprocess) | `site` + `eve`: same image, `EVER_SITE_ROLE=eve`, the build result's command and internal port, no route; `site` depends on `eve` healthy; `EVE_BASE_URL=http://<resource>-eve:<port>` | `state` (`.eve/`) mounted into `eve` | `eve` 1 (singleton, `recreate`); `site` 1–10 |
   | `eve` (attach) | `site` with `EVE_BASE_URL` from a configuration or secret reference | — | as native |

7. **Environment** of `site`: `PORT`, `NITRO_PORT`, `EVER_SITE_DIR`, `EVER_ENV`; the declared `ever.yml` secrets as
   secret references (R81: only declared names); `EVER_RENDER_URL`, `EVER_REVALIDATE_TOKEN`, `EVER_UI_TOKEN`,
   `EVER_LOGS_TOKEN` as references of provider `zero-site` served by `hosting` (resolved just in time by H09's
   resolver; no release, log or event holds their values); `EVER_LOGS_URL`.
8. **Probes and lifecycle.** `site`: startup TCP 3000 with a 120 s budget (render fetch and unpack), readiness TCP every
   5 s, liveness TCP every 30 s. `eve`: the supervisor's states map to H05/H07 primitives — health gate =
   startup/readiness HTTP `GET /eve/v1` on its port, back-off = restart policy, drain = pre-stop that stops new
   sessions, termination grace 300 s (sessions are durable and resume on the next start).
9. **Isolation.** Every site container keeps the same pattern (uid 10001, read-only root, no service-account token; on
   clusters H07 decision 11, on nodes H05 decision 11). The framework sandbox (`node:vm` with egress denied by default,
   Zero 054) stays the project's `ever.yml` choice; the runtime's commercial sandbox default is never used. Process
   isolation for untrusted tenants is the target's isolation level (H30), not a Zero concern.

### 3.3 The `zero-runtime` targets

10. **Two platform-scoped H03 targets**: `zero-runtime:ever` exists while `hosting` is active (not dormant),
    `zero-runtime:local` while `hosting-local` is enabled. Capabilities: `kinds [zero-site]`, `logs` (the `logs` plugin),
    `http_call`; no exec, no metrics (H16), no volumes, so `flue` and `eve` (subprocess) renders are refused there with
    "needs persistent state: place this environment on a server or cluster" (Q-H21-12).
11. **The adapters delegate to the existing code**: `plan` (render changed → `replace`, else `noop`), `apply` =
    `hosting`'s `repoint` + `apply_site` (or `hosting-local`'s swap on next request), `observe` (Deployment status /
    process state), `destroy` = `hosting`'s object removal, `export` = the render bundle plus declared names. Object
    names, namespace, labels and hosts are unchanged; they pass the `compute-conformance` scenarios their capabilities
    claim. The existing `ever-one/*` labels stay on Zero site objects (relabelling would recreate every site's
    Deployment); this is the one exception to the `one.ever.co/*` label rule, and objects this program adds use the new
    prefix (Q-H21-13).
12. **`DeployTarget` stays the Zero front door** (A-H03-1 untouched; the answer to Q-H03-1): `deployments.deploy`
    selects `ever` or `local`; the target's `deploy()` builds the render and hands it to `hosting.deploy`, which
    delivers by `repoint` when the environment's resource is on a `zero-runtime` target and by `deployments.rollout`
    otherwise.

### 3.4 The deploy program

13. **`hosting.deploy`** (H02; replaces the `TASK_FINISHED` consumer flow, keeping its rules): `build` (the runner task
    `0 build --json --target <env>`, same command, runner selection, `install_deps`) → `wait_build` → `record_render`
    (artefact, tier and build-result fields) → `release` (H01 release from the compiled workload) → `deliver`
    (`repoint`, or a child `deployments.rollout`) → `report` (`DeploymentReports`: sticky terminal status, a URL learned
    once, never an invented status). Group `resource-lifecycle` per (project, environment, ref), `Supersede`: a
    superseded or canceled build never delivers (the per-environment race rule of spec 003 decision 18).
14. **Promote and rollback**: on `zero-runtime` targets `repoint` (R76, unchanged); elsewhere H10's release promote and
    rollback. No rebuild either way.
15. **`renderer-zero`** keeps deciding revalidate vs re-bake (Zero 031); a re-bake is `deployments.deploy` and is
    delivered wherever the environment is placed.

### 3.5 Hosts, domains, previews

16. **Host reservations stay in `p_hosting.hosts`** keyed by (project, environment, ref), independent of the target, so
    a move keeps the URL. The shape stays Zero's `site_host` (`<project>[-<env>|-<ref>].<zone>`, one DNS label, hashed
    when long, R151) — `zero-site` is the exception to H06 decision 12's `<resource>-<project>` shape. The zone stays
    hosting's per-installation `zone`; new reservations of non-production environments and refs use
    `ONE_EDGE_NONPROD_ZONE` when the installation sets it (Q-H21-3).
17. **On workload targets the hosts are the `site` process's route**: the reserved host plus the custom domains attached
    through the existing `domains` flow (`p_hosting.domains` mirror; production only, never a preview ref), served by
    H06 on nodes and H07 on clusters. How an `ever.app` host reaches a node (a record in the installation's zone or a
    relay tunnel) is H06's.
18. **Previews**: explicit only unless the project opts into H12's pull-request previews; the preview
    environment's placement decides where refs run. On `zero-runtime` targets spec 012's path is unchanged (the 7-day
    quiet-period reaper); elsewhere each ref is an H12 instance with its own network or namespace
    `ever-<project>-preview-<ref8>` (H05 naming, H07 decision 10) and H12's lifetime (default 7 days). The host comes
    from the shared reservation (`<project>-<ref>.<zone>`) either way and stays reserved after removal.

### 3.6 Runtime calls

19. **`Runtimes::call(project, env, ref, RuntimeCall { method, path, headers, body ≤ 1 MiB }) → RuntimeResponse`** is
    added to the `deploy` contract. On `zero-runtime:ever` it calls the in-cluster `base_url`; on workload targets it
    uses the optional verb `WorkloadTarget::http_call` this spec adds (default `Unsupported`; H05 implements it with an
    agent command `http.call` to the local container, H07 through the Service proxy or `kube.proxy`), limited to the
    `site` process's port and to paths under `/__ever/` and `/_ever/`, 30 s. `renderer-zero` revalidate and the
    console's view reads (R73, R101) move to `call`; `endpoint()` stays for compatibility. These paths are never routed
    publicly.

### 3.7 Placement, isolation, billing

20. **Default placement** of a Zero project's environment: `zero-runtime:ever` where it is offered to the workspace,
    `zero-runtime:local` on a self-host running `hosting-local`, else the workspace's default target, else
    `pending-target` with the console's "add a server or cluster" path.
21. **Untrusted sites never run on the fleet cluster** (architecture §13). `zero-runtime:ever` on the hosted
    installation runs on the fleet cluster and is offered through H03 `target_offers` only to Ever's own workspaces by
    staff grant. Customer workspaces place sites on their own targets or on the Ever-managed node-pool target with
    sandboxed runtimes (H26, H30) (Q-H21-1).
22. **Builds** keep the runner selection (project → team → installation); where the installation's default runner builds
    customer code is H11's (Q-H11-1); nothing here moves builds to the fleet's CI builder pool.
23. **Billing**: `hosting.serving` (hosting minutes) only for `zero-runtime:ever`; a site on a BYO node or cluster is
    covered by the node or cluster fee (no double charge); on Ever-managed pools it is machine time (H24). `DeployGates`
    unchanged (re-points always allowed; published sites keep serving while paused, R152).
24. **Spec 003 decision 9's ResourceQuota** for the sites namespace is rendered by `hosting` with
    `k8s-render::policy::resource_quota` when `hosting.quota` is configured; off by default, so running objects do not
    change until `hosting.quota` is set.

### 3.8 `ever-one site`

25. **New, all off by default** (unset variables change nothing): `EVER_SITE_STATE_ROOT` (default `/state`) and
    `EVER_SITE_STATE_DIRS`: after unpacking, each listed directory of the render is replaced by a symlink to
    `<root>/<dir>` (created empty on first start, kept afterwards); `EVER_SITE_ROLE=eve`: run the build result's Eve
    command in the unpacked render on the internal port, answer health through it, and on SIGTERM stop accepting
    sessions and wait up to the grace period before exiting.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/deploy` | T1 | module `zero` (schema, compile, static registration); `Runtimes::call`; optional `WorkloadTarget::http_call` |
| `crates/contracts/resources` | T1 | identical-static registration rule |
| `crates/plugins/hosting` | T4 | kind registration, tier columns, `zero-runtime:ever` adapter, `hosting.deploy` and `hosting.backfill_resources` programs, `zero-site` reference provider, quota option |
| `crates/plugins/hosting-local` | T4 | kind registration (when alone), tier columns, `zero-runtime:local` adapter |
| `crates/plugins/renderer-zero`, `console` | T4 | runtime calls through `Runtimes::call` |
| `crates/plugins/target-node`, `kubernetes` | T4 | `http_call` (agent `http.call`; Service proxy) |
| `crates/contracts/node-proto` | T1 | `http.call { process key, port, method, path, headers, body }` |
| `crates/runner-agent` | T2 | `site.rs` state directories and Eve role; agent `http.call` |
| `packages/plugins/projects` (Zero project page) | — | "Hosting" card: target, tier, replicas, state volume, "Move to…" |

## 5. Surfaces

Zero's surfaces are unchanged (`0 deploy`, `deployments.*`, previews, domains). `zero-site` resources appear in H01's
resource lists and act through `resources.*` (move = placement change). Convenience: `ever-one sites list --project
<p>`, `ever-one sites place <project> --env <e> --target <tgt>` (an alias of `resources move`), `ever-one sites tier
<project> --env <e>` (the current render's tier and why). MCP tools and console mirror them. Permissions: the existing
`deployments:*` and `resources:*` tokens; placing on a target needs that target's `use` right (H03).

## 6. Acceptance criteria

- **A-H21-1** Every existing `hosting`, `hosting-local`, `renderer-zero` and `deployments` test passes unchanged; a
  seeded site's five objects and its host are byte-equal before and after; `ever-one site` without the new variables
  behaves as before (existing tests).
- **A-H21-2** `zero-runtime:ever` (stand-in API server) and `zero-runtime:local` pass the `compute-conformance`
  scenarios their capabilities claim (deploy, new render, rollback, destroy, logs).
- **A-H21-3** A `native` site deploys to `node-sandbox` and `kube-sandbox`, serves its route, and promotes and rolls back
  with zero new build tasks (task count).
- **A-H21-4** A move between targets keeps the host and never leaves both copies stopped (fake observer).
- **A-H21-5** `flue`: a state marker survives two releases and replicas are held at 1; `eve`: `eve` has no route and is
  unreachable from outside the environment (`site` reachable, control); a redeploy waits for an open session up to the
  grace period.
- **A-H21-6** The tier follows the build result; a result without `layout` is `native`; `flue`/`eve` on a `zero-runtime`
  target is refused with the reason.
- **A-H21-7** Revalidate and view reads reach sites on a node and a cluster through `http_call`; a path outside
  `/__ever/`, `/_ever/` is refused; no edge or cluster route exposes `/__ever/` (route listing; a deliberately public
  route fails the check, control).
- **A-H21-8** No release, log, event or program state holds a render URL or site token value (at-rest proof extended;
  planted token).
- **A-H21-9** `hosting.deploy` with a crash at every step delivers exactly once; a superseded or canceled build never
  delivers (the race tests of spec 003 decision 18 reused).
- **A-H21-10** Hosting minutes are emitted only for `zero-runtime:ever` (a BYO-placed site emits none; control: a
  `ever` site does).
- **A-H21-11** A customer workspace cannot place on `zero-runtime:ever` without an offer (refused), a granted Ever
  workspace can (control).
- **A-H21-12** A preview ref on a cluster gets its own namespace and host, is removed after its lifetime, and redeploying
  the ref brings back the same host.
- **A-H21-13** The backfill creates exactly one `zero-site` resource per existing site environment; a second run changes
  nothing.
- **A-H21-14** The new commands and aliases answer on REST, CLI, MCP and the console (surface-parity test).

## 8. Not in this spec

Building renders into OCI images (H11; Q-H21-4); automatic previews per pull request and preview databases (H12);
domains, certificates and how generated hosts reach nodes (H06); Kubernetes rendering (H07); volumes (H13); backups of a
site's `state` volume (H15's volume policies apply to it as to any volume); runtime logs and metrics beyond the log
ingest (H16); sandboxed runtimes and tenant isolation policy (H30); Ever-managed node pools (H26); hosted Eve billing
and the second cloud; a static-only Zero tier (none in the Zero corpus; a pure static render would be H01's `static`
kind, H11/H06); `0 alias` (unchanged); the hosted dashboard API inside the site runtime (a Zero follow-up).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H21-1 | Where customer Zero sites run on Ever-managed capacity | Never on the fleet cluster; `zero-runtime:ever` there only for Ever's own workspaces; customers use their own targets or the sandboxed node pool where the installation has one. |
| Q-H21-2 | A `0 build --json` that reports no `layout` and no Eve fields | The render is `native`. |
| Q-H21-3 | The zone of hosted sites (`ever.app`, prefix `one-`; dev and stage use `one-dev-` / `one-stage-`) | Per installation; new non-production reservations use `ONE_EDGE_NONPROD_ZONE` when set; existing hosts never change. |
| Q-H21-4 | How a render reaches its target | By signed fetch; images per render are not built here (H11). |
| Q-H21-5 | Eve on Ever-managed capacity | `eve` is allowed on BYO targets; on Ever-managed capacity only with H30's isolation and staff approval. |
| Q-H21-6 | Hosting time for a site on a BYO target | Not billed: the node or cluster fee covers it. |
| Q-H21-7 | `hosting-local` as a workload target | `zero-runtime:local`, self-host only. |
| Q-H21-8 | Replicas for `native` sites | 1 by default; up to 10 on BYO targets; HPA on Kubernetes. |
| Q-H21-9 | The sites' ResourceQuota | Rendered only when `hosting.quota` is configured. |
| Q-H21-10 | Automatic previews per pull request | Explicit only for Zero sites; H12 has the per-project opt-in. |
| Q-H21-11 | Runtime calls through the target or the public URL | Through the target; `/__ever/` is never public. |
| Q-H21-12 | Persistent state on `zero-runtime:ever` (Flue, Eve) | Refused there; those tiers run on servers or clusters. |
| Q-H21-13 | `ever-one/*` labels on existing Zero site objects | Kept: relabelling would recreate every site's Deployment; only new objects use `one.ever.co/*`. |

## 10. Constitution check

I (the kind in a contract module both Zero plugins register; no plugin edges; the `zero-runtime` adapters and the fake
are providers) ✓ · II (no new dependency) ✓ · III (Zero stays Git-first; renders and tokens are references; sites export
as render bundles) ✓ · IV (deploy program transitions and site status live) ✓ · VI ✓ · VII (existing suites as the
guard; conformance; controls) ✓ · VIII (self-host keeps `hosting-local`; no new required service) ✓ · IX ✓ · X (no
behaviour removed; `DeployTarget` kept) ✓ · XII ✓ · XIII (rules R76, R81, R150–R152 kept; One consumes Zero's build
contract, never re-detects) ✓.
