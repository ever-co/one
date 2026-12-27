# Ever One hosting: target architecture

Every name below that already exists in the repository is marked **(exists)** with its path; everything else is
new and is specified by one of the H-specs listed in the [hosting overview](README.md).

**Scope.** Ever One hosts any application, not only Ever Zero sites: the apps Ever builds and the apps customers
build and deploy themselves, with their databases, on Kubernetes (attached or managed), on VPS and other SSH hosts,
and on server fleets at Hetzner and other providers.

This widens Ever One's scope beyond the platform of spec 001 (constitution XIII). It is the numbered decision XIII
asks for; spec H01 records it as **D-H0** so every later spec can cite it.

---

## 1. What Ever One becomes

Ever One is the platform under every Ever product: it runs every Ever App, either globally (one service for every
tenant) or per tenant. This architecture makes that true for **any** workload:

| Who | Deploys what | Where |
|---|---|---|
| Our own products | Ever One itself, and every other app its operator runs | the hosted installation's own Kubernetes cluster (§13), or any target |
| An app vendor (Ever or a customer) | one App, globally or one instance per tenant | Ever-managed capacity or the vendor's own targets |
| A customer team | their own apps, databases, catalog services, jobs | their own servers (SSH/VPS/bare metal/home lab), their own Kubernetes clusters, cloud accounts they connect, or Ever-managed capacity |
| An Ever Zero user | a Zero site/app | the managed runtime (the existing `hosting` plugin) or any target |

Four layers, each a set of plugins behind contracts (constitution I):

```mermaid
flowchart TB
  subgraph surfaces["Surfaces (IX): console · REST/OpenAPI · CLI · MCP · assistant"]
  end
  subgraph app["Application layer"]
    RM["Resource model (H01)<br/>projects · environments · resources · releases"]
    BLD["Builds + registry (H11)"]
    DEP["Releases + deployments (H10)"]
    CAT["Catalog (H22)"]
    DB["Managed databases (H14, H29)"]
    TEN["Per-tenant apps (H20)"]
  end
  subgraph ctrl["Control layer"]
    PRG["Durable programs (H02)<br/>reconcilers · leases · retries"]
    TGT["Compute targets (H03)"]
    SCH["Scheduler (H26)"]
  end
  subgraph data["Data plane (adapters behind the compute contract)"]
    NODE["Node agent ever-node (H04/H05)<br/>SSH-bootstrapped servers, VPS, bare metal"]
    K8S["Kubernetes adapter (H07)<br/>apply or GitOps"]
    VM["VM hosts (H31)"]
    ZERO["Zero managed runtime<br/>hosting (exists)"]
  end
  subgraph infra["Infrastructure layer"]
    PROV["Provisioner + backends (exists, extended H27)"]
    NET["Edge, DNS, TLS (H06) · mesh (H26) · private networks (H32)"]
    STO["Volumes (H13) · backups (H15) · object storage (H34)"]
  end
  surfaces --> app --> ctrl --> data
  ctrl --> infra
  data --> infra
```

## 2. Principles specific to hosting

These sit under the constitution; they do not amend it.

1. **Desired state in Postgres, convergence by programs.** Every resource has a desired spec (what the user asked
   for) and an observed status (what the target reports). Durable programs (H02) converge one toward the other.
   Nothing is fire-and-forget; a restart of every One process loses no operation.
2. **One workload model, many targets.** The resource model compiles to one target-neutral **workload spec**
   (processes, images, ports, routes, env, secrets references, volumes, probes, replicas, resources, schedule).
   Each compute adapter (node, Kubernetes, GitOps render, Zero runtime, VM) implements the same `compute` contract
   and passes the same conformance suite. A resource moves between targets by changing its placement, not its
   definition.
3. **Agents dial out.** A server never needs an inbound port open to One. SSH is used once, to bootstrap
   (`ever-node install`); afterwards the node agent keeps an outbound mutually-authenticated connection to One.
   This works behind NAT, home routers and firewalls, which Ever Nodes (servers and PCs that people connect to
   the platform) need.
4. **Bring your own everything, Ever-managed as an option.** Every target kind exists in two flavours: the user's
   (BYO: their servers, their cluster, their cloud account) and Ever's (managed capacity Ever provisions). The code
   path is the same; only ownership, isolation level and billing differ.
5. **Releases are immutable.** A release = an image digest + a configuration snapshot + the workload spec hash.
   Promote and roll back move releases; neither rebuilds (docs `platform/deployments.md`: "Promote & roll back —
   no rebuild").
6. **No lock-in (constitution III).** Every resource exports to plain artefacts: an OCI image, a Compose file, a
   Kubernetes manifest set, a database dump, a volume archive, an `.env` file. Uninstalling the node agent leaves
   running containers running.
7. **Secrets by reference.** The platform stores secret *values* only in `secrets-ever` (envelope-encrypted, D5),
   or references them in an external backend (`secrets-openbao`, `secrets-doppler`, `secrets-github`, all exist).
   Agents receive secrets just-in-time over the authenticated channel and never write them to disk unencrypted.
8. **Licence hygiene for what we run, not only what we link.** Constitution II covers dependencies. For the
   software One *operates as a service* for others (managed database engines, catalog services on Ever-managed
   capacity), H14 and H22 add a licence policy (§9 below).
9. **Vendor-neutral surfaces.** Provider names appear only inside the provider plugin's own UI (constitution,
   additional constraints).

## 3. The resource model (H01)

Builds on the existing `projects` plugin (exists: `crates/plugins/projects`) and the workspace/tenancy model
(exists: `crates/tenancy`). The existing project is a Zero project bound to a data repo; H01 generalises it.

```text
Workspace (exists)                       billing, members, roles, SSO
└── Project (exists, generalised)        a product or system; may still bind a Zero data repo
    ├── Environment                      production, preview (per ref), development (exist) + custom (e.g. staging)
    │   ├── Resource                     one of the kinds below, placed on a target
    │   │   ├── Release (immutable)      image digest + config snapshot + workload spec hash
    │   │   └── Deployment               a release rolled out to a placement, with status + logs
    │   ├── Variables / secret refs      scoped (workspace → project → environment → resource)
    │   └── Domains                      bound to a resource route
    └── Settings                         sources, build config, notification rules
```

**Resource kinds** (each a plugin-registered kind with its own schema; the core knows only the envelope):

| Kind | What it is | Spec |
|---|---|---|
| `app` | long-running processes from a source (Git, image, upload) with routes | H01, H10, H11 |
| `static` | a built static site, served by `ever-one static` behind the edge in v1 (edge serving later) | H11, H06 |
| `stack` | several processes defined together (imported from a Compose file, a Helm chart or an App manifest) | H05, H07 |
| `database` | a managed engine instance (Postgres, MySQL, MariaDB, Valkey, ClickHouse, …) | H14 |
| `service` | an instance of a catalog template (one-click) | H22 |
| `job` | a scheduled or one-off command in an app's image | H19 |
| `volume` | persistent storage attachable to processes | H13 |
| `tenant-instance` | one tenant's instance of a per-tenant App | H20 |
| `zero-site` | an Ever Zero site (served by the existing `hosting` plugin) | H21 |
| `vm` | a virtual machine (infrastructure cloud) | H31 |

**The App manifest grows into the resource definition.** `ever-app.json` schema v1 (exists: spec 021,
`crates/plugins/apps/schema/ever-app.schema.json`) describes an App for the GitOps render. H01 defines schema
v2 as a strict superset: images from any registry, volumes, jobs, databases of any engine, per-tenant mode,
placement hints, and a `stack` import path. v1 manifests stay valid and their render does not change by a byte.

## 4. Control layer

### 4.1 Durable programs (H02)

Every operation that touches the outside world (create a server, install an agent, build, roll out, back up,
fail over, renew a certificate) is a **program**: a named state machine whose state lives in Postgres, run by the
existing job queue (exists: `crates/db` job queue and durable consumer offsets; the provisioner's reconciler,
spec 018, is the first such loop).

- **Steps are idempotent** and record their outcome before the next step starts.
- **Leases** (row lock + heartbeat + expiry) guarantee one runner per program; a crashed worker's program is
  picked up after the lease expires.
- **Semaphores** (named counters per program) let other parts of the system signal a program ("restart",
  "destroy", "checkup") without races.
- **Children**: a program can start child programs and wait for them (bud/reap), or call a sub-program inline.
- **Retries** with jittered exponential back-off; **deadlines** raise a page-worthy event when a step overstays.
- **Maintenance windows:** any disruptive program (node reboots, database and cluster upgrades, host patching) waits
  on one gate for the subject's `MaintenanceWindow` (type in H01's contract crate, gate in H02).
- Every program transition emits an outbox event (realtime on every screen, constitution IV) and an audit row
  where the operation is user-initiated.

### 4.2 Compute targets (H03)

A **target** is somewhere workloads run. Kinds:

| Target kind | Adapter | Spec |
|---|---|---|
| `node` | one server running `ever-node` | H04, H05 |
| `node-pool` | several nodes scheduled together, with a mesh network | H26 |
| `kubernetes` | an attached cluster (kubeconfig or in-cluster agent), apply mode | H07 |
| `gitops` | a Git repository that a GitOps controller applies (generalises spec 021's render) | H07 |
| `zero-runtime` | the existing `hosting` plugin (`hosting-local`, `runner-k8s`) | H21 |
| `vm-host` | the bare-metal hosts running VMs in one scope and location (the allocator picks the host) | H31 |
| `fake` | `workload-fake`, the in-memory target with fault injection | H03 |

**Existing seams this extends (exists):** `crates/contracts/deploy` (`ever-one-deploy-api`: a `DeployTarget`
ships a project's immutable Zero render and serves it; `hosting`, `hosting-local`, `deploy-fake` implement it;
promote and rollback are `repoint`, never a rebuild; environments `production`, `preview`, `development` plus
custom ones), `crates/contracts/runner` (jobs: PTY, re-bakes, tasks), `crates/contracts/cloud` (providers that
create servers), `crates/contracts/provisioner` (machines for agent runtimes, Ever One API), and the `compute`
plugin (runner and sandbox selection, servers, connected clouds).

H03 adds the **workload** seam next to `DeployTarget` in `crates/contracts/deploy` (a render is one kind of
workload; the existing trait and its three implementations keep working unchanged). The verbs every workload
adapter implements: `capabilities`, `plan(workload, current) → diff`, `apply(diff)`, `status`, `logs(stream)`,
`exec(session)`, `metrics`, `destroy`, `export` (the trait is `WorkloadTarget`; later specs add verbs with
`Unsupported` defaults, H03 decision 1a). A **conformance suite** (`crates/compute-conformance`, modelled on the
existing `crates/platform-conformance`) runs the same scenarios against every adapter, plus a fake adapter
(`workload-fake`, extending `deploy-fake`) for unit tests. A running rollout is never interrupted: a newer release
queues behind it (H10 owns the rollout strategy object; H05 and H07 execute it).

Targets are **workspace-scoped** (BYO) or **platform-scoped** (Ever-managed capacity offered to many workspaces).
Placement = (target, optional pool constraints) chosen per resource per environment.

### 4.3 Scheduler (H26)

For `node-pool` targets One itself places processes on nodes (no external cluster manager): filters (capacity,
labels, architecture, volumes' locality, anti-affinity), then scores (bin-pack by default, spread for replicas).
Placement decisions are recorded on the deployment so they are explainable in the console.

## 5. Data plane

### 5.1 The node agent (H04, H05)

**It already exists in a first form and is grown, not replaced.** A BYO, managed or connected-cloud server
(`p_compute.servers`, kinds `byo` / `managed` / `cloud`) runs **`ever-one connect`** (exists:
`crates/runner-agent/src/connect.rs`, shipped as the `ever-one-agent` container): it authenticates with a server
token stored only as its SHA-256 hash, exchanges a single-use enrollment token from cloud-init on first connect,
heartbeats with machine facts and a boot id, long-polls for runner jobs (`byo:<server>`), and is metered by time
(`compute.byo_minutes`, `compute.node_minutes`, spec 013). Cloud-init already installs Docker and cuts containers
off from the cloud metadata address. H04 turns this agent into the **node agent** (working name `ever-node`; its
packaging is H04's Q-H04-1), keeping the server rows, tokens, enrollment and meters:

- **Install:** unchanged paths (paste the `docker run` / binary command shown once; cloud-init for created
  servers), plus a new **SSH bootstrap**: One opens one SSH session with a per-server key pair (private key in
  `secrets-ever`) or the user's key, validates the host, installs the engine and the agent, and closes the session.
- **Identity:** the server token stays for compatibility; H04 adds mutual TLS with a node CA, reusing the Instance
  CA design of spec 018 and the re-enroll hardening of spec 016.
- **Link:** the long-poll becomes one persistent outbound WebSocket (long-poll kept as the fallback) to
  `one-api.ever.co` (or the self-hosted API), multiplexing commands (apply, observe, exec open/close, logs, metrics,
  file ops), event uploads and metrics/log batches, with a frame at least every 5 s. Interactive sessions
  (terminal, exec, VM serial console) are **not** carried on the link: the link carries the open request and the
  agent dials the console session through the relay, as runner agents do (H18; the console channel rules of
  constitution IV). With several One replicas, a command reaches the replica holding a node's link through Postgres
  (`p_compute.links` + `LISTEN/NOTIFY`, H04). Bounded queues everywhere.
- **Duties:** container engine control (Docker Engine default, Podman second provider, through the engine API),
  edge proxy configuration (H06), WireGuard mesh peers (H26), volume and backup operations (H13, H15), host
  metrics (cgroups + /proc), host hardening (firewall baseline, automatic security updates, SSH policy) (H30),
  self-update from signed releases.
- **Offline behaviour:** the node keeps running what it last applied. It reconciles locally against its last
  desired state, so a lost link never stops production traffic.

### 5.2 Kubernetes (H07)

Two modes for one adapter:

- **Apply mode:** One holds a scoped credential (or runs an in-cluster agent that dials out, the same link as
  `ever-node`) and applies with server-side apply as field manager `ever-one`, into one namespace per
  project-environment. It renders Deployments/StatefulSets, Services, Gateway API routes (Ingress when the cluster
  has no Gateway API), PVCs, CronJobs, NetworkPolicies, PodDisruptionBudgets, HorizontalPodAutoscalers,
  ExternalSecrets or Secrets, and operator CRs for databases (H14).
- **GitOps mode:** the same render written to a Git repository and proposed as a pull request (generalising spec
  021's `apps::render`, which stays byte-identical for v1 manifests). This is how an installation's own apps go
  through its GitOps repository and GitOps controller (§13).
- **Helm charts** are a source for `stack` resources: rendered by One, applied as plain manifests (no Helm release
  state in the cluster).

### 5.3 Zero runtime (H21)

The existing `hosting` plugin (Zero renders served at `one-<project>.ever.app`, previews `one-<project>-<ref>.ever.app`)
becomes one adapter of the compute contract, so Zero apps can also run on nodes and on any attached cluster, and
the hosting features built here (domains, logs, metrics, backups) apply to them.

### 5.4 VM hosts (H31)

Bare-metal hosts (Hetzner dedicated, other bare-metal providers, home-lab servers) run `ever-node` in host mode
and a VMM (Cloud Hypervisor, Apache-2.0/BSD, written in Rust). This is the infrastructure-cloud layer: VMs, block
storage, private networks, firewalls, load balancers (H31, H32), and it is what Ever-managed capacity runs on when
Ever owns the metal.

## 6. Build pipeline (H11)

- **Inputs:** a Git ref (H08), an uploaded archive, or nothing (image source).
- **Strategies:** `dockerfile`, `detect` (Ever's own Rust language detector that writes an explicit, ejectable
  Dockerfile for the common stacks; a cloud-native-buildpacks provider as the second strategy), `static` (build
  command + output dir, served in v1 by the `ever-one static` role of the existing binary behind the edge, one path
  for nodes and Kubernetes; serving straight from the edge is a later option), `stack` (Compose/Helm/App manifest:
  build each image that has a build context).
- **Engine:** BuildKit (Apache-2.0) on **build nodes** (any node or pool marked `builder`) or as Kubernetes pods.
  Builds never run on the One API process. Build cache per project on the builder; remote cache in the registry.
- **Registry:** a built-in OCI registry per install (Apache-2.0 implementation, behind the `registry` contract)
  plus external registries with credentials. Images are signed and get an SBOM (reusing spec 020's signing).
- **Logs** stream live (exists: `logs` plugin, relay frames spec 012).
- **Billing:** builds on Ever-managed builders are **runner machine time** on the existing `RunnerSeconds` meter
  (H11); builds on a workspace's own builders cost nothing extra (its nodes are already metered). Spec 013's
  "builder time" (D18) is people's active time and is unchanged; it is not a build meter.

## 7. Networking

- **Edge per node (H06):** contract `edge`, default provider `edge-caddy` (Apache-2.0, configured through its admin
  API by the agent; on-demand TLS, ACME HTTP-01 and DNS-01), second provider `edge-native` (a Rust proxy, later).
  Routes, redirects, path routing, basic auth, IP allow-lists, rate limits, header rules, TCP/UDP passthrough,
  zero-downtime upstream switching during rollouts.
- **Domains and DNS (H06):** the existing `domains` plugin (exists) gains verification, automatic DNS records
  through a `dns` contract (exists as a contract crate: `crates/contracts/dns`; providers `dns-doh`, `dns-fake`
  exist; H06 adds Cloudflare, Hetzner DNS, DigitalOcean DNS, Route 53, and manual), wildcard certificates, custom
  certificates. **Generated domains:** `ever.app`, one zone for every installation and for Ever Works' managed Apps (every
  One host starts with `one-`; One's own development and staging use `one-dev-` and `one-stage-`; decision D17); self-hosters set their own wildcard.
  **Certificates are stored by One** (keys sealed) and re-delivered to any node that serves the host, so a replaced
  node never re-issues; DNS-01 runs in One so DNS tokens never reach nodes. Routes carry a `maintenance` flag that
  serves a maintenance page while workloads are down.
- **Mesh (H26):** WireGuard between nodes of a pool, peers distributed by One; internal DNS
  `<resource>.<environment>.internal`; internal load balancing.
- **Kubernetes:** Gateway API / Ingress + cert-manager on attached clusters; a cluster whose TLS ends at an external
  edge keeps it there.
- **Private networks, firewalls, load balancers, floating IPs (H32)** for the VM layer.

## 8. Data services

- **Managed databases (H14):** engine drivers behind a `database-engine` contract: PostgreSQL, MySQL, MariaDB,
  Valkey (Redis-compatible), ClickHouse, FerretDB (MongoDB-compatible on PostgreSQL), and more as catalog
  templates. On nodes: containers managed by the node agent, backed up by one-shot backup runs (H15). On Kubernetes: operators where a
  mature permissive one exists (CloudNativePG for PostgreSQL), StatefulSets otherwise.
  Public exposure with TLS through the edge's TCP routing; credentials rotation; extensions; connection pooling.
- **PostgreSQL HA, PITR, read replicas, forks (H29):** WAL archiving to object storage, control-plane-driven
  failover on nodes, CloudNativePG on Kubernetes; "fork" = restore to a new instance at a timestamp (also feeds
  preview environments, H12).
- **Backups (H15):** schedules, retention, encryption (the export format of spec 019: tar → zstd → age), any
  S3-compatible destination (exists: `storage-s3`), verification by test-restore, volume backups, and One's own
  backup.
- **Object storage and KMS as services (H34)** for the infrastructure cloud.

## 9. Licence policy for operated software (H14, H22)

Constitution II gates code we ship. When One *operates* third-party software for others (Ever-managed capacity),
an extra rule applies: an engine or catalog service whose licence restricts offering it as a service (SSPL, BSL,
RSAL, the Elastic License, Commons Clause) is **not offered on Ever-managed capacity**; it may still be deployed by
a user on their own target from the catalog, marked with its licence. Copyleft licences that do not restrict service
use (GPL, LGPL, MPL) and network-copyleft licences (AGPL) for **unmodified** upstream images are allowed; the
catalog shows the licence of every template.

## 10. Identity, access, billing

- **Access (H23):** builds on `crates/tenancy` (exists: roles, custom roles, `TenancyAuthorizer`) and `sso-oidc`
  (exists). Adds per-project and per-environment role bindings, attribute (tag) conditions, deploy tokens, scoped
  API tokens, approval rules for protected environments, and the audit views.
- **Billing (H24):** time, never a cut (constitution III, D18, spec 013 exists): node-hours under management for
  BYO targets, machine time at cost for Ever-managed machines and shared capacity, builds on Ever-managed builders
  as runner machine time (`RunnerSeconds`, H11), people's builder time as spec 013 defines it, and the meters the
  infrastructure cloud adds (VM time, block storage, load balancers, CI runner minutes, object storage, KMS; H31–H34,
  listed in H24). There is **no database-time meter**: a database costs the workload and volume time it uses (H24
  Q-H24-4). Storage is GiB-hours and egress is `EgressBytes`, both passed through at provider cost. Quotas and
  spend caps reuse the existing billing plugin.

## 11. Surfaces

Every action exists once in the action layer and is exposed in the console, REST/OpenAPI, CLI (`ever-one` binary
and the `0` CLI where it applies), MCP and the assistant (constitution IX). H25 defines the console information
architecture for hosting (project canvas, resource pages, live status everywhere, onboarding to a first deploy in
under a minute). H36 closes the remaining programmability gaps (outgoing webhooks, an infrastructure-as-code
provider, SDKs).

## 12. Self-hosting (H35)

`docker compose up` stays the whole required set (constitution VIII). H35 adds the one-command installer for a
fresh server (the control plane plus its own node agent on the same machine, so a single VPS can host One and the
apps), upgrades with channels, One's own backup and restore, and air-gapped installs.

## 13. Where things run on a hosted installation

A hosted installation runs its own services on one Kubernetes cluster (the **fleet cluster**), shared with its other
production workloads; a new cluster is added only for a genuinely different failure or security domain. That leads
to these placement rules:

| Workload | Placement | Why |
|---|---|---|
| The installation's own apps (Ever One and the apps its operator runs beside it) | the fleet cluster, GitOps mode (spec 021 render → the installation's GitOps repository) | trusted code, existing pipeline |
| **Untrusted customer workloads** (apps, Zero sites, catalog services, builds) on Ever-managed capacity | **never on the fleet cluster**. Dedicated rented capacity (cloud or dedicated servers) as `node`/`node-pool` targets running the node agent, with sandboxed runtimes (H30); a dedicated Kubernetes cluster for customers only when staff approve one | a different security domain from the fleet's production workloads |
| Customer databases on Ever-managed capacity | on the customer capacity above (H14), **never on the fleet's shared Postgres** | capacity and isolation |
| Builds of customer code | builder nodes in the customer capacity (H11), **never the fleet's CI builder pool** | shared builders, service-account tokens on runner pods |
| Zero sites of the installation's own workspaces | the fleet cluster | trusted content, existing pipeline |
| Zero sites of customers | customer capacity (the untrusted-workload row above), never the fleet cluster | different security domain (H21 Q-H21-1) |
| Agent machines (Ever Ops' agent instances) | provisioner targets per specs 014–018 | set by those specs |

**How servers are reached:** both, by design. SSH is used **once** to bootstrap (and for repair/uninstall when the
agent is down); the steady-state control path is the **dial-out agent** (H04). This honours "the platform never
calls into customer clusters" for daily operation while still letting a user attach a server by address.

**Billing path:** D18 (spec 013) is the canonical price model for hosting: builder (people) time, nodes under
management, Ever-managed machine time at cost; H24 extends it (builds as runner machine time, no database-time
meter, §10). H24 keeps the ledger behind a seam, so the system that settles the ledger is a provider change, not a
rewrite.

## 14. What already exists and is reused (do not rebuild)

| Need | Existing piece | Path |
|---|---|---|
| Plugin model, manifests, permissions, tiers | plugin API + host + tier check | `crates/plugin-api`, `crates/plugin-host`, `tools/check-crate-tiers.mjs` |
| Tenancy, roles, SSO | tenancy, `sso-oidc`, `teams` | `crates/tenancy`, `crates/plugins/sso-oidc`, `crates/plugins/teams` |
| Events to every screen | outbox → bounded hub → SSE/WS | `crates/db`, `crates/realtime` |
| Long jobs | job queue, schedules, consumer offsets | `crates/db`, `crates/plugin-api` |
| Console PTY | console plugin + session channel | `crates/plugins/console` |
| Projects, deployments, domains, logs, secrets | existing plugins | `crates/plugins/{projects,deployments,domains,logs,secrets,secrets-*}` |
| Runners | `runner-local`, `runner-docker`, `runner-k8s`, `runner-triggerdev`; relay | `crates/plugins/runner-*`, `crates/runner-agent` |
| Servers + their agent | `p_compute.servers` (byo/managed/cloud), server tokens, enrollment, heartbeat, long-poll jobs, `ever-one connect`, the `ever-one-agent` image, cloud-init with metadata cut-off, time meters | `crates/plugins/compute/src/servers.rs`, `crates/runner-agent/src/connect.rs` |
| Deploy targets | `DeployTarget`, `DeployTargets`, `DeploymentReports`, `repoint`, environments | `crates/contracts/deploy`, `crates/plugins/deployments` (`p_deployments.deployments`, `pointers`, per-ref previews) |
| Cloud providers | `cloud` contract (sizes, regions, platform vs team credentials), `cloud-digitalocean` | `crates/contracts/cloud`, `crates/plugins/cloud-digitalocean` |
| Machines on providers | provisioner + Hetzner, Proxmox, Kubernetes backends; DigitalOcean cloud plugin | `crates/plugins/provisioner*`, `crates/plugins/cloud-digitalocean` |
| Agent enrollment, Instance CA, mTLS | instance agent, provisioner v1 identity issuance | `crates/instance-agent`, spec 016, spec 018 |
| Image builds, signing, catalogue | image pipeline v1 | spec 020 |
| Export format, verification, wipe | export before destroy | spec 019 |
| App manifest, catalogue API, GitOps render | `apps` plugin | `crates/plugins/apps`, spec 021 |
| Kubernetes server-side apply client | inside `hosting` (H07 factors it out into a `k8s-apply` crate) | `crates/plugins/hosting` |
| Zero site hosting | `hosting`, `hosting-local`, `renderer-zero` | `crates/plugins/hosting*` |
| Billing by time | billing plugin, ledger, spec 013 | `crates/plugins/billing`, `crates/ledger` |
| Object storage | `storage-fs`, `storage-s3` | `crates/plugins/storage-*` |
| Notifications, mail, webhooks | `notifications`, `mail-*`, `webhooks`, `webhooks-svix` | `crates/plugins/*` |
| DNS | `dns` contract, `dns-doh`, `dns-fake` | `crates/contracts/dns`, `crates/plugins/dns-*` |
| Inference endpoints | inference gateway v0 | spec 017 |
| Platform API conformance | `platform-fake`, `platform-conformance` | `crates/platform-*` |
