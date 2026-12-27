# Spec H50: Cloud resources and customer-cloud clusters — One creates what it does not run, in the customer's own cloud account, with a plan before every change and nothing hidden

**Parents:** [H01](../022-resource-model/spec.md), [H02](../023-durable-programs/spec.md),
[H09](../030-config-secrets/spec.md), [H22](../043-service-catalog/spec.md), [H27](../048-cloud-providers/spec.md),
[H28](../049-managed-kubernetes/spec.md), [H07](../028-kubernetes-targets/spec.md),
[H52](../073-ai-operator-agent-access/spec.md) (change sets); the H50 row of the [README](../hosting/README.md).

---

## 1. What this adds

H14 and H34 run databases and object storage on One's capacity; H27 creates machines. H50 covers the rest of a
customer's cloud account: resources One **creates but does not run** (a provider-managed database, a bucket, a queue, a
DNS zone, a third-party service) and **provider-managed Kubernetes** created through a delegated role.

| Piece | Where |
|---|---|
| **The infrastructure-as-code runner**: kind `infra` (a module plus inputs), runs, state, outputs, inventory, drift, imports, policy | new plugin `crates/plugins/iac`, schema `p_iac` |
| **The `iac-engine` contract**: providers `iac-tofu` (OpenTofu, MPL-2.0, operated), `iac-fake` | new `crates/contracts/iac-engine` (T1); `crates/plugins/iac-{tofu,fake}`; `crates/iac-conformance` |
| **The run job**: `ever-one iacrun` in an isolated system run with short-lived credentials | `crates/iac-runner` (T2); image `ever-one-iac`; H19's `WorkloadTarget::run` |
| **The cloud-resource catalog**: H22 templates of `type: cloud` | `crates/contracts/catalog` and the `catalog` plugin (additive); `ever-co/one-catalog/cloud/` |
| **Provider-managed clusters**: cluster class `provider` beside H28's `self` | `managed-k8s` plugin (additive); new `crates/contracts/k8s-control-plane` (T1); providers in `cloud-aws`, `cloud-gcp`, `cloud-azure`, `cloud-fake`, and `k8s-cp-iac` |
| **Delegated roles**: permission sets, bootstrap templates, federation instead of stored keys | `compute` plugin cloud accounts (H27, additive) |
| **Machine claims, health checks and the remediation ladder** | `managed-k8s` (additive); type `RemediationPolicy` in `crates/contracts/deploy` |
| **Inventory and two-way drift** for stacks and clusters | `iac`, `managed-k8s` |

## 2. User scenarios

1. **A managed database from the catalog (P1).** In project `shop` a user picks "PostgreSQL (provider
   managed)", account `aws-prod`, region `eu-central-1`, size `small`. One shows the plan (7 resources to create) and a
   monthly estimate; after approval the run applies and `${{ shopdb.url }}` resolves in `api` as a secret. *Test:*
   `iac-fake` and fake cloud APIs end to end; live tier with `iac-tofu`.
2. **A change is a plan first (P1).** Changing `size` gives a change set "1 to update in place". Changing the engine
   major gives "1 to replace" and asks for the typed address. *Test:* golden plan summaries; refusal without it.
3. **Drift (P1).** Someone raises the storage size in the provider console. The nightly check reports one changed
   attribute; "Accept" writes the value into the stack's inputs, "Revert" plans the way back. *Test:* fake mutation.
4. **A cluster in the customer's account (P1).** A workspace runs the bootstrap command once, then creates `prod`:
   private subnets in three zones, an on-demand system pool, a spot pool 0–10. One creates the control plane, pools and
   add-ons, attaches the cluster as an H07 target and lists every created object with a link into the provider console.
   *Test:* conformance on the fake; live tier on each of the three providers.
5. **Edited outside One (P1).** An engineer scales the spot pool to 6 in the provider console: One adopts the count and
   records it. A removed tag shows `drifted` with "restore". *Test:* fake mutations; policy `enforce` as control.
6. **An unhealthy machine (P2).** A worker on an own server stays `NotReady` for 5 minutes: One reboots it, then resets
   and rejoins it, then claims a free machine. With 3 of 5 unhealthy it touches nothing. *Test:* fake clock.

## 3. Decisions

### 3.1 Ownership and the `infra` kind

1. **Plugin `iac`** (ids `irn_` run, `isv_` state version, `idr_` drift report; no `token_prefixes`) depends on no
   plugin. It registers kind `infra`, reaches clouds only through the engine in a run job, proposes changes through
   H52's `ChangeSets` slot, stores secrets through `SecretsBackend` and runs jobs through `WorkloadTarget::run`.
2. **An `infra` resource is one stack:** `{ module, engine { id: tofu, version }, inputs, secret_inputs {refs}, accounts
   { <alias>: cla_… }, state { backend: one (default) | own, config }, run_on, drift { schedule, policy },
   on_environment_delete, policy_overrides }`. It lives in an environment like any resource (H01), with labels and
   `prevent_destroy`; a release row records each applied plan (no image).
3. **Module sources:** `git` (an H08 connection, repository, ref and path; pinned to a commit at plan time), `registry`
   (an exact version from the engine's public registry or the mirror in `iac.registry_mirror`), `inline` (files of a
   catalog entry revision, ≤ 1 MiB). A module must carry the engine's dependency lock file; a missing one fails the plan
   with the command that creates it. Module code is data to One: only the runner parses it.
4. **Engines are operated, never linked.** `iac-tofu` drives the unmodified **OpenTofu** release binary (MPL-2.0)
   through its command line and JSON output. MPL-2.0 is outside constitution II's list for linked code, so the binary
   exists only in the runner image (pinned version, SHA-256 and release signature checked at image build, licence text
   and source link included) and runs as a separate process. Supported: the newest three minors. Provider plugins
   (mostly MPL-2.0) are downloaded by the engine inside the job by lock-file hash. A composition engine inside a cluster
   (Crossplane, Apache-2.0) fits the same contract as `iac-crossplane`: phase E.
5. **The `iac-engine` contract** is pure functions on One's side: `versions`, `capabilities`, `job(phase, context) →
   JobSpec` (argv, environment names, files), `parse_event`, `parse_plan → PlanSummary` (per change: address, type,
   provider, action `create | update | replace | delete | import | read`, before, after, why replaced; output changes,
   counts, a hash), `parse_state → outputs and inventory`. Sensitive attributes are `"(secret)"` in a summary.

### 3.2 Runs

6. **A run is program `iac.run`** (H02, exclusivity group `iac:<resource id>`), kinds `plan`, `apply`, `destroy`,
   `refresh`, `import`, `drift`. Steps: `queue` (limits) → `prepare` (pin the module commit, resolve inputs through H09,
   mint credentials and the state token) → `job` (`WorkloadTarget::run`, `kind: system`: init → validate → plan to a
   plan file and JSON; log source `iac`) → `summarise` (`parse_plan`, policy, estimate; the plan file is sealed and
   stored with its hash) → `propose` (`ChangeSets::plan_op`, action `iac.apply { run, plan_hash }`) → wait for approval
   → `apply` (a second job applies **that plan file**, nothing else) → `record` (state version, outputs, inventory,
   release row) → `publish`. A crash between `apply` and `record` re-reads state; it never applies twice.
7. **Approval follows H52 and H23.** An empty plan ends `no_changes`. A person's plan on an unprotected environment with
   only `create` and in-place `update` may be applied by its author in the same request (`auto`, still a change set with
   a diff). Any `delete` or `replace`, a protected environment, an agent or token author and every `destroy` run need
   approval; H23's `ActionApprovals` (`action: iac.apply`) applies on top. A plan is void (`stale`) when the state
   serial, the inputs' generation or the module commit changed after it was made.
8. **Where the job runs** (`run_on: auto` picks in order): a builder of the workspace (H11); a node or cluster of the
   stack's environment; the installation's own node on a single-node install (H35); Ever-managed runner capacity (**Ever
   cloud only**). It runs image `ever-one-iac:<engine version>` at H30's level for untrusted code where the target
   offers one, on its own network, with no engine socket, a read-only root, 1 vCPU and 2 GiB, timeout 60 minutes
   (maximum 6 hours). Egress is open on the workspace's capacity and goes through H45's proxy with logging on
   Ever-managed capacity. An engine never runs in One's process.
9. **Credentials for a run** come from the stack's cloud accounts (H27 decision 6): federation first (decision 30), then
   role assumption from the installation's identity, then stored keys as an H09 lease. They reach the job as the
   environment variables each provider's tooling already reads, live for the timeout plus 5 minutes and are redacted
   from logs (H30 decision 18). **A plan job gets the account's read-only role** when it has one (the bootstrap creates
   `…-plan` and `…-apply`), so planning an unreviewed module cannot change anything.
10. **Cancellation and concurrency.** One run per stack; a newer queued plan supersedes an older queued or waiting one;
    a running apply is never interrupted by a new request. Cancel in `plan` stops the job; in `apply` the runner
    interrupts the engine, waits up to 5 minutes, saves state and unlocks; a forced stop needs the typed stack name and
    leaves `needs_attention` with the lock held until `iac.state.unlock`. Stacks that refer to each other's outputs
    apply in dependency order (H09's graph); cycles are refused.
11. **Destroy and `prevent_destroy`.** `iac.destroy` is refused while the resource has `prevent_destroy`; entries of a
    stateful class set it at creation. In any plan, a `delete` or `replace` of a type in the **stateful type list**
    (databases, buckets, disks, DNS zones, keys; shipped per provider, extendable per workspace) needs the typed
    resource address at approval.
12. **When the environment is deleted** (H01 decision 11) a stack follows `on_environment_delete`: `destroy` (a child
    run, in reverse dependency order; default for preview and `disposable` stacks), `block` (the delete is refused
    naming the stack; default for stateful classes), `retain` (module and state are exported to the workspace as a
    sealed archive, cloud objects are tagged `one.ever.co/retained=true` and left; default for `backend: own`).
13. **Limits** (H24 quotas): `iac.stacks` 5 / 50 / 500 per workspace, `iac.concurrent_runs` 1 / 3 / 10; 200 resources
    per stack; state ≤ 64 MiB, plan JSON ≤ 32 MiB, logs ≤ 20 MiB per run; 30 runs kept per stack.

### 3.3 State, outputs, inventory

14. **State held by One (default).** One serves the engine's HTTP state protocol at `/v1/iac/state/{resource id}` (read,
    write, lock, unlock) to a **state token** bound to one run, its phase and its lock id. Each write is a version
    (`isv_`: serial, lineage, size, SHA-256, run), compressed, sealed with the installation seal keys and stored through
    the `storage` contract, or in `p_iac.state_blobs` (≤ 16 MiB each) when the installation has no storage provider.
    Kept: the last 50 versions and one per day for 90 days. A lock is a row with a holder run and a heartbeat, released
    only when that run has ended. `iac.state.pull|restore|unlock` are guarded, audited and `closed` to agents.
15. **State held by the user** (`backend: own`): the backend block goes to the engine as written, with credentials from
    the named account or secret inputs. One stores no state and reads outputs and inventory after each run.
16. **Outputs become H09 outputs.** After `apply` and `refresh`, non-sensitive outputs go to `p_iac.outputs` (JSON ≤ 64
    KiB each; members through `.<key>` and `[n]`); sensitive ones become H09 secrets on the resource and are never
    stored in `p_iac`. A dynamic-outputs hook (§11) makes `${{ shopdb.host }}` work like any kind's output, with H09's
    secrecy propagation and redeploy-on-change; a plan that removes a referenced output fails the policy check.
17. **Outputs as bindings (H44).** An entry declares `provides[]`: `database` (the resource is a valid target of binding
    kind `database`: host, port, database, user, password and url mapped from outputs), `bucket` (registered as an
    external bucket of H34, so a `blob-store` may use it as backing), `variables` (default: named outputs).
18. **Inventory and tags.** `p_iac.inventory` lists every object in state: address, type, provider, provider id, region,
    name, a link into the provider console for known types, tag and drift status. Every object carries
    `one.ever.co/managed-by=ever-one`, `…/workspace`, `…/project`, `…/environment`, `…/resource` (H27's label rules,
    mapped to each provider's allowed characters). Catalog modules must take the input `ever_tags`; for other modules
    the runner writes an override file with provider-level default tags where the provider has them.

### 3.4 Policy, cost, drift, import

19. **Policy checks run on the plan summary, in One, before a change set is proposed.** Rules at workspace, project and
    environment scope (the narrowest wins per key): `allowed_providers[]`, `deny_types[]`, `allow_types[]`,
    `allowed_regions[]` (plus H56's `Jurisdictions::allow`), `max_monthly_estimate`, `unknown_cost: allow | refuse`,
    `max_deletes` (0 without the typed confirmation), `require_tags`. A failed check ends the run `policy_failed`.
20. **Cost estimates.** An entry carries `cost.items[] { label, quantity expression, price: sku query | rate_card }`;
    SKU prices come from the provider pricing APIs H27 already reads (additive `cloud` verb `price_sku`, default
    `Unsupported`); a rate card carries `as_of`. Shown before create and on every plan; other modules show none.
21. **Drift detection.** Per stack, daily at a spread minute by default (`off` allowed): a `drift` run does a
    refresh-only plan with the read-only role and stores a report (`idr_`): changed attributes, objects deleted outside,
    objects that lost a tag. Policy `report` (default; event `iac.drift_detected`) or `enforce` (proposes the reverting
    plan; decision 7 still applies). `iac.drift.accept` refreshes state and, where the entry maps the attribute to an
    input, **writes the provider-side value into the stack's inputs** (two-way); `revert` plans back.
22. **Import.** `iac.import { items[] { address, id } }` plans with import blocks; the plan must show imports only, else
    it lists the differences. Entries offer "adopt existing"; imported objects are tagged on the next apply.

### 3.5 The cloud-resource catalog

23. **A cloud entry is an H22 template with `type: "cloud"`** (default `service`). Instead of processes, volumes and
    databases it has `module`, `engine`, `providers[] { source, version, licence }`, `class: database | bucket | queue |
    cache | dns-zone | saas | cluster | other`, `accounts[] { alias, provider, permission_set }`, `outputs[] { name,
    secret }`, `provides[]`, `cost`, `preview`, `stateful`, `regions`. New input types: `cloud-account`, `cloud-region`
    (allowed by the account and by H56's jurisdiction check), `cloud-size`. Deploying one creates an `infra` resource.
24. **The initial catalog** (AWS, Google Cloud, Azure): managed PostgreSQL, MySQL and a Redis-compatible cache; object
    bucket; message queue and topic; DNS zone; container registry; secret-manager secret; content-delivery distribution;
    a managed Kubernetes cluster for other providers (decision 32); `saas` entries that take a vendor API token.
25. **Licences.** Engine providers are operated software (H14's rule): a `service-restricted` provider is refused in the
    catalog and, for a user's own module, on Ever-managed runner capacity; the lint records each licence.
26. **Previews** (`preview`, per entry, overridable per resource): `own-small` (a per-ref stack with the entry's
    `preview_inputs`: smallest size, no replica, `disposable`, destroyed with the preview), `shared` (previews refer to
    the template environment's stack under H12 decision 5's `preview.share` rule, never production), `none`. Default
    `own-small` for entries that create in under 10 minutes, else `shared`. Untrusted previews (H12 decision 9) get
    neither `shared` nor a cloud credential.
27. **Updates and curation.** A new revision shows H22's notice with the plan as its diff; automatic updates apply only
    plans with no `replace` and no `delete`. Stages for cloud entries: C1 lint (schema, `ever_tags`, outputs, lock file,
    no local-command provisioners) → C2 licences → C3 init with locked providers and validate → C4 full cycle on
    `iac-fake` → C5 **plan only against the real provider with a read-only sandbox credential** (live tier, nightly) →
    C6 apply and destroy weekly for entries marked `apply_test`, under a budget cap.

### 3.6 Delegated roles in the customer's account

28. **Permission sets.** A cloud account (H27) gains `permission_sets[]`: `servers` (H27's policy), `cluster`, `catalog`
    (the needs of the enabled entries) and `cost-read` (optional): versioned least-privilege templates per provider.
    Creates must carry One's tags; changes and deletes need the object to carry them; the roles for nodes and the
    control plane are **created by the bootstrap**, so One's role only passes those named roles and never administers
    identities.
29. **Bootstrap, run once by the customer.** `cloud.accounts.bootstrap { provider, sets[] }` returns a provider-native
    template and the exact command: an AWS CloudFormation template (roles `ever-one-plan` and `ever-one-apply`, a trust
    policy with an external id, an identity provider for One's issuer), `gcloud` commands (custom role, service account,
    workload identity pool), `az` commands (role definition, app registration with a federated credential). When a
    release grows a set, the account page shows the permission diff; nothing fails until a feature needs it.
30. **Federation over stored keys.** `Credentials` gains `Federated { audience, role }`: One's issuer (H30 decision 18a)
    signs a 10-minute token with `sub = cloud-account:<cla id>`, exchanged at the provider for a session. The provider
    must reach the issuer's discovery URL; an installation without a public address falls back to role assumption (AWS)
    or stored keys, and the account page says which is in use.

### 3.7 Provider-managed Kubernetes

31. **Cluster class `provider`.** `p_managed_k8s.clusters` gains `control_plane: self (default, H28) | provider`. A
    provider cluster has no host steps, no PKI held by One and no etcd snapshots; it shares H28's pools, add-on
    catalogue, maintenance window, upgrade preflight, H07 attach and billing. Contract `k8s-control-plane`
    (`ControlPlaneProvider`: `preflight`, network, cluster and pool `ensure` / `get` / `delete`, `list_owned`, a
    15-minute admin credential, prices) is idempotent by tag and uses H27's `CloudError`.
32. **Providers.** `eks` (registered by `cloud-aws`), `gke` (`cloud-gcp`), `aks` (`cloud-azure`), `fake` (`cloud-fake`):
    direct API clients sharing each plugin's client and retries (H27 decision 2). **`k8s-cp-iac`** serves any other
    provider through a catalog entry of class `cluster` whose outputs are endpoint, CA and a credential command: coarser
    (a pool change is a stack plan) but no new code per provider.
33. **Create** (`k8s.cloud_create`; a plan with an estimate is shown first): `preflight` (permission set version,
    quotas, version, zones, address ranges: no overlap with H26 pools or peered networks, never the provider's default
    network range) → `network` (new, with private subnets in up to three zones and outbound NAT, or an existing one by
    id) → control plane → `identity` (the cluster's issuer registered for workload identity; One's role mapped to
    cluster admin) → the **system pool** (on-demand, 2 nodes) → H07's in-cluster agent (dial-out) → add-ons → smoke
    checks (H28 decision 16) → attach as an H07 target → `running`.
34. **API endpoint.** `private` (default): the endpoint is open to One's outbound addresses (H47) only until the
    in-cluster agent connects, then private; with `bootstrap_access: peered` it is never public and One reaches it
    through an H47 external network. `public` needs `api_allow_cidrs`. After bootstrap One uses only the agent link.
35. **People's access.** `ever-one k8s kubeconfig|proxy` tunnels to the in-cluster agent, which calls the API server
    with impersonation headers for the One user and H28 decision 19's groups; RBAC is H28's; tokens last 15 minutes and
    are audited. The customer's own cloud identities keep working. Break glass is the provider console.
36. **Node pools:** `{ name, capacity: on-demand | spot, sizes[] (up to five for spot), zones[], min, max, desired,
    disk_gib, arch, labels, taints, max_surge }`. Spot pools get label `one.ever.co/capacity=spot` and a
    `PreferNoSchedule` taint; a process opts in with `placement.capacity: spot | on-demand | any` (default `any` in
    preview environments, `on-demand` elsewhere). Add-ons and the agent stay on the system pool (never spot, at least 2
    nodes). Interruptions use the provider's drain and raise `cluster.spot_interrupted`.
37. **Node autoscaling:** the provider's own, else cluster-autoscaler (Apache-2.0); non-system pools may use `min: 0`.
38. **Add-ons.** H28's catalogue gains a profile per class: on provider clusters the provider's CNI and CSI stay (as
    provider add-ons) and One installs metrics-server, snapshot-controller, Gateway API with Envoy Gateway (Apache-2.0)
    behind one provider load balancer, cert-manager, and H28 decision 15's optional set.
39. **Upgrade and delete.** Upgrade: H28 decision 24's preflight, the control plane by one minor, pools by surge,
    add-ons; the provider's end-of-support dates raise H28's warnings. Delete: typed name → manifest export (no etcd
    snapshot exists) → volumes listed → detach → load balancers and volumes made by in-cluster controllers → pools →
    control plane → network objects One created → identity entries. Only tagged objects are deleted.
40. **Visibility and two-way drift.** `k8s.observe` (every 5 minutes) reads the cluster, pools and tagged objects into
    the cluster inventory with console links. Provider-side changes in the **adoptable set** (pool counts, `min`/`max`,
    sizes, labels, a patch version, add-on versions) are written into One's desired state (`cluster.adopted_change`);
    anything else (endpoint exposure, a removed tag, a deleted pool, network edits) sets `drifted` with a diff and the
    choices restore or accept. Policy: `adopt` (default), `enforce` (reverts adoptable changes too), `report`.
41. **Cost per cluster:** an estimate from inventory × provider prices; with `cost-read`, the billed cost by tag, daily.

### 3.8 Machine pools, health and remediation

42. **Machine claims (seam to H28).** A `self`-class pool may use `source: machines { selector }`: it claims free
    servers of the workspace (H04) whose labels match, runs H28's host steps, and on release runs `k8s.reset` and a wipe
    check before the server is free again. A server has at most one claim (`p_managed_k8s.machine_claims`).
43. **Health checks and the ladder.** `RemediationPolicy { unhealthy[] { condition, status, after }, ladder[] { rung:
    reboot | reinstall | replace, retries, wait }, max_unhealthy: 40 %, max_concurrent: 1, cooldown: 10 min }`; default
    conditions: `Ready` false or unknown for 5 minutes, or not joined after 20. Above `max_unhealthy` nothing is
    remediated and the cluster is `NeedsHuman` (a monitoring fault must not drain a fleet). Executors: cloud pools of
    `self` clusters use H27 `power`, then replace; machine pools reboot, reset and rejoin, then claim another machine;
    provider pools default to the provider's node repair (`executor: provider`; One observes and alerts), or `one`. The
    type lives in `crates/contracts/deploy` so H26 and H31 can adopt it.

### 3.9 Fee, meters, events

44. **Fees are time.** Provider clusters bill like H28's: nodes under management through `ControlPlaneCents` (key
    `k8s:<id>`, gate `ByoKubernetes`, $10 minimum per cluster per period); the provider bills the customer for the rest.
    Stacks and catalog resources carry **no fee** in v1 (Q-H50-5). Run jobs on Ever-managed runner capacity are
    `RunnerSeconds` (detail `iac:<size>`) at cost; on the workspace's capacity and when self-hosted, nothing.
45. **Events** (H17): `iac.plan_ready|applied|failed|policy_failed|drift_detected|needs_attention`,
    `cluster.adopted_change|drifted|spot_interrupted|remediation`, `cloud.account_role_outdated`. Topic
    `iac:<workspace>`.

### 3.10 Surfaces (constitution IX)

46. **Actions.** Stacks are edited with `resources.create|update` (H01). `iac.plan|apply|destroy|refresh|import|cancel`,
    `iac.runs.list|get|logs`, `iac.outputs.list`, `iac.inventory.list`, `iac.drift.list|get|accept|revert`,
    `iac.state.versions|pull|restore|unlock`, `iac.policy.get|put`, `iac.modules.inspect`; entries through H22's
    `services.*`; `cloud.accounts.bootstrap|role_diff`; H28's `k8s.*` with `control_plane: provider`, plus `k8s.adopt`,
    `k8s.inventory`, `k8s.drift.get|accept|restore`, `k8s.cost`, `k8s.health.get|put`, `k8s.machines.list|release`.
    **REST** `/v1/iac/…`, `/v1/managed-k8s/…`, `/v1/compute/cloud-accounts/{id}/bootstrap`. **CLI** `ever-one infra …`,
    `ever-one k8s …`, `ever-one cloud bootstrap`. **MCP** tools for each except state pull, restore and unlock.
    **Permissions** `iac:read|plan|apply|destroy|state`; H28's `k8s:*`; H27's `cloud:*`.
47. **Console.** `infra` resources on the project canvas with outputs as edges (H25); resource tabs Plan and runs (diff
    by action, before and after, policy results, estimate, typed address on stateful deletes), Outputs, Inventory,
    Drift, State. Catalog filter "Cloud resources". Cluster wizard with the bootstrap step; cluster tabs Pools, Add-ons,
    Inventory, Drift, Health, Cost. Account page: permission sets, role, federation.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/iac-engine`, `crates/iac-conformance` | T1 / T6 | new: `IacEngine`, `PlanSummary`, `RunEvent`, `Inventory`, registry slot; the scenario kit |
| `crates/plugins/iac`, `iac-tofu`, `iac-fake` | T4 | new: kind `infra`, `p_iac`, programs, state endpoint, policy, cost, drift, imports, actions, topic; the two engine providers (argv and parsers; the fake interprets a JSON module against fake cloud APIs) |
| `crates/iac-runner` | T2 | `ever-one iacrun`: work directory, override files, engine process, event stream, interrupt handling |
| `crates/contracts/k8s-control-plane` | T1 | new: `ControlPlaneProvider`, registry slot, conformance scenarios |
| `crates/plugins/managed-k8s` | T4 | class `provider`, `k8s.cloud_*` programs, `k8s.observe`, inventory, drift, claims, health, cost |
| `crates/plugins/cloud-aws`, `cloud-gcp`, `cloud-azure`, `cloud-fake`, `k8s-cp-iac` | T4 | providers `eks`, `gke`, `aks`, `fake`; the stack-driven provider; `price_sku` |
| `crates/contracts/cloud`, `crates/plugins/compute` | T1 / T4 | `Credentials::Federated`, `price_sku`, `permission_sets`, bootstrap templates, `role_diff` |
| `crates/contracts/catalog`, `crates/plugins/catalog`, `tools/catalog-ci` | T1 / T4 | template `type: cloud`, input types, the deploy path to `infra`, stages C1–C6 |
| `crates/contracts/resources`, `deploy` | T1 | `KindRegistration.outputs_dynamic`; kind hook `pre_delete`; `RemediationPolicy`; `placement.capacity` |
| `crates/provisioner-mocks` | T6 | doubles for the three managed-cluster APIs (with a policy evaluator) and the catalog's resource APIs |
| `packages/plugins/iac`, `managed-k8s`, `compute`, `catalog` | — | the pages of decision 47 |

## 5. Surfaces

See decisions 46–47.

## 6. Acceptance criteria

- **A-H50-1** With `iac` and `iac-*` off the installation boots and every H01–H28 test passes unchanged.
- **A-H50-2** `iac-conformance` passes on `iac-fake` (every change) and on `iac-tofu` (nightly against the fake cloud
  APIs; live tier on a real account): init, plan, apply, empty plan, update, replace, destroy, import, interrupt.
- **A-H50-3** Apply executes exactly the approved plan file: an input changed after approval voids the change set
  (`stale`), a plan with another hash is refused (control: the unchanged plan applies); crash injection at every step of
  `iac.run` ends with one applied plan, one state version and one release row.
- **A-H50-4** The plan job holds only the read-only role: a module that creates during plan fails on the fake cloud with
  a permission error; its apply job succeeds (control).
- **A-H50-5** No credential, secret input or sensitive output appears in run logs, plan summaries, change-set diffs,
  events, `p_iac` tables or release rows (planted values).
- **A-H50-6** `${{ <infra>.<output> }}` resolves at release time, sensitive ones as secrets; a changed output redeploys
  its referrers; a plan that removes a referenced output fails the policy check.
- **A-H50-7** State: two concurrent runs never both hold the lock; retention holds after 60 writes; a restore makes a
  new version; run A's token is refused for stack B and after run A ends. With `backend: own` the state endpoint
  receives no write and outputs and inventory are still recorded.
- **A-H50-8** Policy: a denied type, a region outside the list, an estimate above the cap and a stateful delete without
  the typed address each stop the run with nothing applied.
- **A-H50-9** Drift: a changed attribute on the fake cloud is reported; `accept` writes the mapped input and the next
  plan is empty; `revert` and policy `enforce` propose the opposite change.
- **A-H50-10** Every object an entry creates on the fake cloud carries the five tags and is in the inventory with a
  provider id; an untagged object is reported.
- **A-H50-11** Environment delete: `block` refuses naming the stack; `retain` leaves and tags the objects and exports
  state; `destroy` removes them in reverse dependency order.
- **A-H50-12** An entry with `provides: database` is a valid `database` binding target; a bucket entry backs a
  `blob-store`. `own-small` creates and destroys a per-ref stack; `shared` is refused for a production template and for
  untrusted previews.
- **A-H50-13** Every v1 entry passes C1–C4 in CI; C5 runs in the live tier and skips without credentials.
- **A-H50-14** `k8s-control-plane` conformance passes on `fake` (every change) and on `eks`, `gke`, `aks` against their
  doubles; the live tier creates, upgrades by one minor and deletes a cluster on each.
- **A-H50-15** A provider cluster on the fake attaches as an H07 target; its endpoint is private after bootstrap.
- **A-H50-16** Each bootstrap output grants exactly its set's permissions (golden files); the double's policy evaluator
  refuses a create without One's tags and a delete of an untagged object. With a public issuer the account stores no
  secret and the double receives `sub = cloud-account:<id>`; without one the fallback is shown.
- **A-H50-17** A process with `placement.capacity: on-demand` never lands on a spot pool; add-ons stay on the system
  pool; a `min: 0` pool scales from zero on a pending pod (live tier).
- **A-H50-18** Cluster drift: a pool count changed at the provider is adopted under `adopt` and reverted under
  `enforce`; a removed tag sets `drifted`; delete removes only tagged objects (double counts).
- **A-H50-19** `kubectl` through the proxy acts as the One user: a member cannot read a namespace of a project they
  cannot write, an owner can; both are audited.
- **A-H50-20** Remediation runs rung by rung within its retry limits; above `max_unhealthy` no machine is touched; a
  released machine passes the wipe check before another cluster may claim it.
- **A-H50-21** A provider cluster produces `ControlPlaneCents` by node time; a run on Ever-managed runner capacity
  produces one `RunnerSeconds` event; a self-hosted installation produces none.
- **A-H50-22** Every action of decision 46 works from REST, CLI, MCP (state actions excepted) and the console.

## 8. Not in this spec

Databases and object storage One runs (H14, H34); machines and their networks (H27); clusters on machines and their host
steps (H28); hosted control planes on Ever-managed capacity (an H28 option); a lifecycle engine that
needs a management cluster; partner add-ons and compliance mode (H53); the infrastructure-as-code provider **for One
itself** (H36); configuration as code (H48); peering (H47); cost insights (H54); regions (H56).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H50-1 | An MPL-2.0 engine binary, shipped and operated | Allowed: a separate unmodified program in the runner image, never linked, replaceable behind the contract; the same licence rule as Q-H58-9. |
| Q-H50-2 | A second real engine | Not in v1: `iac-fake` satisfies the two-provider rule; `iac-crossplane` (Apache-2.0) is phase E. |
| Q-H50-3 | Native cluster drivers or everything through the engine | Native drivers for the three large providers (typed errors, fast pool changes, drift adoption); `k8s-cp-iac` for the rest. |
| Q-H50-4 | Default drift policy | Stacks `report`; clusters `adopt` for the adoptable set. |
| Q-H50-5 | A fee on stacks and catalog resources | None in v1: there is no time of ours to bill. Clusters use the existing node-under-management fee. |
| Q-H50-6 | Applying one's own plan without a second person | A person, on an unprotected environment, when the plan only creates or updates in place. |
| Q-H50-7 | Where state lives without object storage; billed cost from the provider | In Postgres, sealed, ≤ 16 MiB per version; billed cost only when the customer grants `cost-read`. |
| Q-H50-8 | The first connection to a private API endpoint | A temporary allow-list for One's outbound addresses, closed when the agent connects; `peered` avoids it. |
| Q-H50-9 | Provider node repair or One's ladder on provider pools | The provider's, observed by One; `executor: one` is opt-in. |

## 10. Constitution check

I (plugins; `iac-engine` and `k8s-control-plane` are contracts with a fake and real providers; no sibling edges) ✓ · II
(linked code stays MIT / Apache-2.0 / BSD / ISC; the engine and its providers are operated programs recorded with
licence, version and digest; Q-H50-1) ✓ · III (billing by time only; nothing running is stopped for a quota; a stack
exports with module and state) ✓ · IV (every run, drift and cluster change through the outbox) ✓ · V (plan summaries and
inventory are paged and indexed) ✓ · VI ✓ · VII (a control for every absence; planted secrets) ✓ · VIII (Postgres only)
✓ · IX (decision 46) ✓ · XII ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | Addition |
|---|---|
| H01, H09 | `KindRegistration.outputs_dynamic` (a resolver for kinds whose outputs are data), read by H09's resolver; a changed dynamic output triggers redeploy-on-change; kind hook `pre_delete → Allow \| Block(reason) \| Retain` asked by the environment delete program; `placement.capacity` |
| H19 | system runs accept `network: isolated`, an explicit image and an interrupt signal with a grace period |
| H22 | template `type: cloud` with decision 23's fields and input types; curation stages C1–C6; `services.deploy` creates an `infra` resource for such entries |
| H23, H52 | `ActionApprovals` action `iac.apply`; `Action::plan` of `iac.apply` returns the stored plan summary; state actions are class `closed` |
| H24 | `RunnerSeconds` detail `iac:<size>`; provider clusters under `ControlPlaneCents`; quota keys `iac.stacks`, `iac.concurrent_runs`, `k8s.provider_clusters` |
| H27 | `Credentials::Federated`; `permission_sets[]`, bootstrap templates and `role_diff` on cloud accounts; verb `price_sku`; `cloud-aws`, `cloud-gcp`, `cloud-azure`, `cloud-fake` register `k8s-control-plane` providers |
| H28 | `clusters.control_plane`; add-on profiles per class; pool fields `capacity`, `sizes[]`, `source`; `min`/`max` become live; machine claims; `RemediationPolicy`; inventory and drift tables |
| H07 | the in-cluster agent proxies API calls with impersonation; `placement.capacity` maps to node selectors and tolerations |
| H30 | the issuer signs `sub = cloud-account:<id>` tokens for `compute` and `iac` (slot `IdentityTokens::mint`); the run job's isolation profile; threat rows (a module is untrusted code; state is a secret store) |
| H12, H34, H44 | preview hook for kind `infra` (`own-small`, `shared`, `none`); an `infra` resource with `provides: bucket` registers an external bucket; binding kind `database` accepts an `infra` target with `provides: database` |
| H47 | `extnet-peering` accepts a provider cluster's network; One's outbound addresses feed the bootstrap allow-list |
| H16, H17, H25 | log source `iac`; decision 45's events; canvas edges from stack outputs |
| H26, H31, H54 | H26 and H31 may adopt `RemediationPolicy` and machine claims (nothing required now); H54's cost attribution reads the stack inventory and the cluster cost rows through a slot |
