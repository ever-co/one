# Ever One — the execution engine under Ever Ops (scope and contract)

*Ever One™ is `ever-co/one` (Apache-2.0; Rust backend + SolidJS; the all-in-one platform for Ever apps:
teams, projects, deployments, environments, observability, billing; `one-app.ever.co`, docs
`one-docs.ever.co`). Ever Ops does not run machines itself: it asks Ever One to. The three specs here
are **Ever One plugins** and the contract Ever Ops consumes.*

**Shorthands.** In these specs, in the specs that build on them and in code comments, **PS** is the
[provisioning spec](specs/provisioning-spec.md), **IA** the [instance-agent spec](specs/instance-agent-spec.md)
and **IG** the [inference-gateway spec](specs/inference-gateway-spec.md): `PS §4.1` is section 4.1 of the
provisioning spec, `IA Q-NEW-I3` an id that the instance-agent spec defines.

## 1. What Ever One provides to Ever Ops (as general platform APIs)

| Service (Ever One plugin) | What | Spec |
|---|---|---|
| **Provisioner** | Machines per agent instance through **pluggable targets, chosen per tenant/client**: Kubernetes (by default a **gVisor-sandboxed pod per instance** in a per-tenant namespace; a **KubeVirt VM per instance** only when the tenant's target policy asks for VM isolation; on Ever's hosted installation **only on the dedicated agent cluster**), Hetzner Cloud, Proxmox, other clouds, later **Ever Nodes**; images, lifecycle (create/start/stop/hibernate/export/restore/destroy — a machine is destroyed only after a workspace export Ever One verified in full), capacity, cost tags and the signed monthly `CostStatement` | [`specs/provisioning-spec.md`](specs/provisioning-spec.md) |
| **Agent runtime** | The binary on each machine: enrollment, secrets lease, runtime adapters (**Claude Code / Agent SDK, Codex, OpenClaw, OpenHands from day one**; Ever Zero agents when ready), task loop with the approval gates of the engagement's `gate_mode`, meter/diary emission, operator sessions, hardening (a VM profile and a gVisor sandbox profile) | [`specs/instance-agent-spec.md`](specs/instance-agent-spec.md) |
| **Inference gateway** | Model proxy: provider keys, routing per task class, USD-per-working-hour budgets, usage accounting, kill switches; its usage statement feeds the inference column of the provisioner's `CostStatement`, billed **at cost to the provider** through Ever Ops' payout statement — Ever One shows no price to a buyer | [`specs/inference-gateway-spec.md`](specs/inference-gateway-spec.md) |
| **Network** | Tailscale mesh/ACLs, egress allowlists, no inbound; `bao-edge` secrets proxy | in the provisioning and instance-agent specs |
| **Hosting** | Running customers' deliverables (Ever apps, Ever Zero sites) — Ever One's core business, shared with the services above | the [hosting specs](../hosting/README.md) (spec 022 onward) |

Self-hosting: Ever One (`ever-co/one`), Ever Ops (`ever-co/ops`) and Ever Now (`ever-co/now`) are
all Apache-2.0 and self-hostable. A fully self-hosted stack is Ever Now (commerce) + Ever Ops
(operations) + Ever One (execution); a self-hosted Ever Ops may point at a self-hosted Ever One or at
Ever's hosted one.

## 2. The contract (Ever Ops → Ever One) — general, versioned, tenant-aware

Internal, mTLS, versioned APIs owned by Ever One; Ever Ops is the first client, Ever Apps hosting and Ever
Zero agents are the next.

**Contract ownership.** Ever One owns all three contracts; each is defined once, and Ever Ops' API
documentation (its Runtime API and Ever One contract sections) only points to these sections:

| Contract | Authoritative definition | Served by |
|---|---|---|
| **Provisioner API** | [provisioning spec](specs/provisioning-spec.md) §2A.3 (the ownership table is in its §2A) | Ever One |
| **Instance link** (Runtime API `/v1/instance/*`) | [instance-agent spec](specs/instance-agent-spec.md) §0A, §3.3 (enrollment), §7.1 (frames); types in `crates/contracts/instance-proto` | Ever Ops implements it: enrollment at `ops-instance.ever.co`, the rest on the tailnet |
| **Inference API** | [inference-gateway spec](specs/inference-gateway-spec.md) §3.2 | Ever One |

- **Provisioner API** — machines, lifecycle verbs, identity issuance, exports (verified in full by Ever
  One, re-encrypted for the customer on hand-over, retention enforced by Ever One), batches (team
  fan-out), capacity, per-tenant quotas and **target policy** (which backend a tenant/client may use, and
  whether Kubernetes placements need VM isolation), cost report and the signed `CostStatement` (the only
  Ever One document Ever Ops books), images, runtime releases; events stream. Full endpoint table:
  provisioning spec §2A.3.
- **Runtime API** — spoken by the agent runtime; **defined by Ever One, implemented by Ever Ops**: one
  mTLS WebSocket `/v1/instance/link` with its frame catalogue (tasks, actions, questions, diary, health,
  `config.update` with `gate_mode`), plus enroll, `/meter-events`, `/uploads`, `/github/token`,
  `/cert/renew` and `/secrets/lease` (Ever Ops items only) (instance-agent spec §0A).
- **Inference API** — Ever Ops registers instance budget/policy (five policy layers: platform →
  provider → customer → engagement → instance); the runtime calls the gateway with a per-instance token
  the gateway mints; usage/cost read-back per provider; kill switches (inference-gateway spec §3.2).
- **Secrets** — OpenBao roles per instance issued by Ever One (`bao-edge`); machines never see provider
  or customer tokens.

## 3. Boundaries

- The chain is **an agency's site → Ever Now → Ever Ops → Ever One**: Ever Now is the
  commerce master (profiles, prices, checkout, payments), Ever Ops the operations master (engagements,
  operators, approvals, diaries, metering, provider payouts), Ever One the execution engine.
- Ever One knows **machines, runtimes, budgets, usage, targets** — not prices (Ever Now's), approvals or
  diaries (Ever Ops'). It receives opaque `instance_id`s plus `provider_id` / `customer_id` labels for
  isolation, quotas and cost attribution. **Ever One never talks to buyers about money**: it reports
  machine and inference usage at cost to Ever Ops in one signed monthly `CostStatement` (kinds `machine`,
  `storage`, `egress`, `inference`), which Ever Ops deducts on the provider's payout statement.
- Target selection is **policy, not code**: a tenant's policy names the allowed backends (e.g. "EU
  Hetzner only", "our own k8s", "VM isolation on Kubernetes", "trials on Proxmox"); the provisioner plugin
  for each backend implements one trait.
- **Agent machines are product cattle**: the Hetzner servers, the per-tenant Kubernetes sandboxes and
  the Proxmox agent VMs that the provisioner creates may be destroyed by the provisioner at engagement
  end or after 72 h hibernation **only after a verified workspace export** to object storage, kept for
  the client's retention period (7–180 days, enforced by Ever One itself), with an audit record and two
  approvals for a production archive destroy. Machines and services other than agent machines are never
  destroyed this way.
- **Agent workloads never run on the clusters that run the installation's own services**; those
  clusters are not targets. Kubernetes placements on the hosted installation run only on the dedicated
  agent cluster (gVisor `RuntimeClass`, Cilium, ceph-csi with one key per volume; provisioning spec §3.8).
- Text that reaches a buyer's tools names the platform **"via Ever"** only; Ever One and its
  runtime never put "Ever One" or "Ever Ops" into a buyer's channel.

## 4. Where the code goes

`ever-co/one`, in its real layout: contracts `crates/contracts/provisioner` and
`crates/contracts/instance-proto`; plugins `crates/plugins/provisioner` (API, jobs, OpenAPI document) and
`crates/plugins/provisioner-{k8s,hetzner,proxmox}` (the k8s plugin reuses the client of
`crates/plugins/runner-k8s`), `crates/plugins/agent-runtime` (released as a binary baked into images),
`crates/plugins/inference-gateway`, all under the existing plugin host (`crates/plugin-host`,
`crates/plugin-api`); image definitions under `deploy/docker/` (`deploy/docker/agent-base/`); the
operator CLI `ever-one provision` in `crates/server/src/provision.rs`. There is no `infra/` or
`services/` folder. Names: `ever-one-*` for namespaces, deployables, secrets (`kv/ever-one/*`) and
buckets; metrics `co_*` (Ever Ops keeps the metric registry); errors go to a self-hosted GlitchTip, one
project per Ever One app, DSN optional for self-hosters.

## 5. Decisions

- Ever One runs the machines, runtimes and inference for Ever Ops; Ever Ops never provisions anything
  itself.
- Targets are pluggable and chosen per tenant (provisioning spec §2C).
- Every supported runtime is available from day one.
- The contracts are general Ever One APIs from day one, not Ever Ops-specific ones.
- **Kubernetes isolation is per-tenant policy.** The default is a **gVisor-sandboxed pod per instance**
  (`runtimeClassName: gvisor`) in a per-tenant namespace with a ResourceQuota, a NetworkPolicy egress
  allowlist and a PVC per instance (export before destroy); a **KubeVirt VM per instance only when the
  tenant's target policy asks for VM isolation** (`isolation: vm`), or such tenants are placed on a
  Hetzner / Proxmox target (provisioning spec §2C, §3.8). On the hosted installation the Kubernetes
  target exists only on the dedicated agent cluster: the clusters that run the installation's own
  services are never targets and never host agent workloads. CI tests the plugin against kind, and the
  gVisor isolation probes run nightly on the agent cluster.
