# Provisioning specification (Ever One plugin `provisioner`): agent machines, targets, images, network, lifecycle

> **Key decisions.** The provisioner is a set of **Ever One plugins** in **`ever-co/one`** (Apache-2.0,
> Rust + SolidJS; `one-app.ever.co`, docs `one-docs.ever.co`): the API and job host
> `crates/plugins/provisioner` and one plugin per target backend,
> `crates/plugins/provisioner-{k8s,hetzner,proxmox}` (later `provisioner-nodes` and other clouds), all
> loaded by Ever One's plugin host and following its conventions (`crates/plugin-host`,
> `crates/plugin-api`; the host is specified in the repo's `specs/001-platform`). Deployed as
> `ever-one-provisioner`.
> - **Targets are plugins, chosen per tenant/client.** A Kubernetes backend (§3.8) runs, on the hosted
>   installation, **only on the dedicated agent cluster**: by default a **gVisor-sandboxed pod per instance** (`runtimeClassName: gvisor`) in a
>   per-tenant namespace with a ResourceQuota, a NetworkPolicy egress allowlist and a PVC per instance
>   that is exported before it is destroyed; a **KubeVirt VM per instance only when the effective target
>   policy asks for VM isolation** (`k8s_isolation: vm`), otherwise such tenants are placed on a Hetzner or
>   Proxmox target. Hetzner (§3.5) and Proxmox (§3.6) stay; other clouds sit behind the same trait
>   (§3.9); Ever Nodes come later (§3.7). A **target policy** per tenant and per client (§2C) decides
>   placement, including trial placement.
> - **General Ever One API.** The Provisioner API (§2A) has tenant + quota semantics and
>   versioning; Ever Ops is client #1, Ever Apps hosting and Ever Zero agents are the next callers. The
>   contract carries `tenant_id`, `client_id` and opaque labels, no Ever Ops-specific field (§2A.6 maps
>   Ever Ops onto it).
> - **All runtimes from day one.** The base image bakes and enables Claude Code / Agent SDK,
>   Codex, OpenClaw and OpenHands, with a reserved slot for Ever Zero agents (§4.2).
> - **Operated and automated agents.** Machines are identical; `managed` (`true` = a
>   human-operated agent, `false` = an automated one) is an informational label (§1); an automated
>   instance simply gets no operator assignment (§7.3 P12) and no operator session.
> - **At-cost pass-through.** The cost report and the monthly cost statement (§9.3) have precisely
>   defined fields and are the source of the at-cost usage line that Ever Ops deducts on each provider's
>   payout statement. Ever One never prices anything for a buyer (Ever Now is the commerce master).
> - **Agent machines are product cattle.** The provisioner may destroy them at
>   engagement end or after 72 h hibernation **only after a verified workspace export** retained for the
>   client's retention period (`retention_days`, 7–180, default 30), with an audit record (A12, §7.4
>   H0–H1, §7.8).
> - **Self-hosting.** Ever One runs self-hosted (compose or Kubernetes); target plugins use the
>   operator's own credentials; secrets live in OpenBao or in Ever One's built-in backend (§2D).
> - **This spec and the runtime spec agree** on: SPIFFE certificates, 7 days, renewed at ⅔ (§5.4);
>   `enroll.toml`, `/srv/workspace`, `/opt/ever-instance-agent` (§5.1, §8.1); unprivileged supervisor
>   `ever-agent`, root only in oneshot units (§4.4); metrics scraped over the tailnet (§6.2, §10.1); an
>   encrypted export instead of VM snapshots (§7.6, §7.8); P10–P12 are Ever Ops' (§7.0, §7.3); §2A.3 is
>   the contract; the inference gateway mints the inference token (§7.3 P3).
>
> **Ever One and Ever Ops.** The machine half of the platform is an Ever One service. **Ever Ops** (`ever-co/ops`, `ops-app.ever.co`) is the
> control plane that owns customers, providers, engagements, teams, approvals, the work diary, metering,
> billing and budget *policy*; it calls this service through the **Provisioner API** (§2A), the contract
> of [`../README.md`](../README.md) §2. Ever One knows machines, targets, images, network, secrets
> material, capacity and cost: it receives opaque ids (`instance_id`, `tenant_id`, `client_id`) and the
> caller's labels (for Ever Ops: engagement, team engagement, agent, tier), never names, prices or
> diaries. The secrets backend (OpenBao roles or the built-in backend), `bao-edge`, the Instance CA, the
> tailnet and the platform targets' accounts are Ever One's; a tenant-owned target runs on the tenant's
> credentials, held by Ever One (§2C). Read "the platform" below as **Ever Ops** where it means the
> control plane (customers, engagements, approvals, diary, budgets policy, operator assignment) and as
> **Ever One** where it means machines, runtime or inference; §2A and §7.0 say which side runs every step.
> "Client" in this spec means a tenant's customer (an Ever Ops **customer**). "Provider" in Ever Ops
> wording is the **tenant** (an agency on Ever Ops, not the platform); inside §3 "provider" means the
> machine backend.

*Build-level spec for the "machine" half of the Ever Ops architecture (machine, operator plane,
security, identity), owned by Ever One. The agent runtime that runs on each machine is
[`instance-agent-spec.md`](instance-agent-spec.md) (IA); the model path is
[`inference-gateway-spec.md`](inference-gateway-spec.md) (IG). Its settled choices are **Q-NEW-P<n>** in
§13; the shorthands PS, IA and IG are defined in [`../README.md`](../README.md).*

An implementer should be able to build everything below without asking questions. Where a value is a
default, it is a config key with that default, never a constant in code.

**Names.** Deployables, repos, namespaces, secrets paths, buckets, labels and metrics use Ever One
names: `ever-co/one`, `ever-one-*` (namespaces and deployables), `kv/ever-one/*`,
`ever-one-archive-*`, the label prefix `one.ever.co/`, and the metric prefix `co_` (registered in Ever
Ops' metric registry, the one registry for both). The instance URI SAN is
`spiffe://one.ever.co/instance/<id>` (Ever One's trust domain, §5.4). Wire- and host-level identifiers
that other specs and the image share keep their own names: the binary `ever-instance-agent` and its
paths, the image family `ever-agent-base`, the users `ever-ops`/`ever-agent`, the token prefixes
`etie_`/`etlp_`, the `Ever*` alerts, the firewall `ever-agent-default`, the config prefix `EVER_PROV_*`,
the nftables table `inet ever_egress` and the `X-Ever-*` headers.

---

## 0. Premises

The facts this spec builds on. The last column says what changes if one of them stops holding.

| # | Premise | If it changes |
|---|---|---|
| A1 | Code lives in **`ever-co/one`** as Ever One plugins (README §4), following the plugin host's conventions (`crates/plugin-api`: manifest, capabilities, migrations, registration; `crates/plugin-host`; the repo's `specs/001-platform`), in the repo's real layout: the trait and its types in `crates/contracts/provisioner` (next to Ever One's existing `crates/contracts/cloud` `CloudProvider` seam used by `compute` and `cloud-digitalocean`; a backend that already has a `CloudProvider` reuses its API client and its `Credentials::Platform` / `Credentials::Token` split, §2C); the instance-link wire types in `crates/contracts/instance-proto` (IA §0A); the backend plugins `crates/plugins/provisioner-k8s` (its Kubernetes API client is the one `crates/plugins/runner-k8s` already uses), `crates/plugins/provisioner-hetzner` and `crates/plugins/provisioner-proxmox` (later `provisioner-nodes`, §3.7, and other clouds, §3.9); the Provisioner API, its OpenAPI document `crates/plugins/provisioner/openapi.yaml` and its `machine.*` jobs in `crates/plugins/provisioner`; the machine binary in `crates/plugins/agent-runtime` (released as a binary baked into images, IA); the inference gateway in `crates/plugins/inference-gateway` (IG); image definitions under `deploy/docker/agent-base/` (next to the existing `deploy/docker/one`); the tailnet policy under `deploy/tailscale/`; the operator CLI `ever-one provision` in `crates/server/src/provision.rs` (§11); test fakes in `crates/test-utils`. The repo has no `infra/` or `services/` folder. Callers (Ever Ops in `ever-co/ops`) hold only a Provisioner API client crate generated from the OpenAPI document of §2A. | Paths change, contract does not. |
| A2 | Jobs run on Ever One's outbox/jobs machinery in `crates/db` (at-least-once delivery, per-job row with `attempt`, `run_after`, `last_error`); Ever Ops runs its own copy of the same machinery for the engagement-level orchestration (§7.0). Every step must therefore be idempotent on both sides. | — |
| A3 | Ubuntu **26.04 LTS** is the base, from the provider's `ubuntu-26.04` system image; where a provider has no 26.04 image, Packer builds from `ubuntu-24.04` and runs `do-release-upgrade`. | Image build step 1 changes. |
| A4 | **Platform Hetzner targets** (the installation's own account, §2C): one project per environment (dev may share the stage project, with label `one.ever.co/env=dev`), shared by every tenant whose target policy allows them; tenants and clients are separated by labels, placement groups, firewall selectors, tailnet tags and quotas (§2B). A tenant that contracts for hard isolation gets its own project behind the same plugin (Q-NEW-P15); a tenant may also register **its own** Hetzner project as a tenant-owned target with its own token (§2C). One read+write API token per project. | §3.5 label filters gain the env (and the tenant when projects are split). |
| A5 | **Hetzner bills a powered-off server in full**; only deleting it stops the charge, so powering a server off saves nothing. This spec therefore adds a machine sub-state `hibernated` (server deleted, encrypted data volume kept) under the instance states `paused`/`suspended`; the instance state list does not change. | If resume speed matters more than cost, raise `hibernate_after` (Q-NEW-P1). |
| A6 | Hetzner Cloud has **no event webhooks**. This spec therefore polls `/actions/{id}` and runs a 5-minute reconciliation sweep (§7.9) instead of waiting for server-event webhooks. | — |
| A7 | Hetzner Cloud Volumes have **no snapshot API**, and server snapshots do **not** include attached volumes. Client data therefore lives on a LUKS-encrypted volume. Its "snapshot" is an encrypted export made by the application (§8.4), not a provider snapshot. | — |
| A8 | On the hosted installation, both sides' **services** run on the installation's own Kubernetes cluster and are exposed **on the tailnet** through the Tailscale Kubernetes operator; agent machines never run on the clusters that run the installation's own services (§3.8). **Ever One**: the `provisioner` (Provisioner API, mTLS, reachable only from callers, never from instances), the `inference-gateway` (`tag:inference-gateway`), `bao-edge` and the Loki push endpoint (`tag:platform`). **Ever Ops**: the Runtime API `instance-api` (link, meter, diary, cert renew, secret lease; `tag:runtime-api`) and the connector gateway's instance-facing API (`tag:gateway`). Only the enrollment endpoint is public: the **caller's** `POST {runtime_api_public_url}/v1/instance/enroll`, registered once per caller (§2A.1; Ever Ops: `https://ops-instance.ever.co`; the host is the caller's choice). A self-hosted Ever One runs the same pieces on the operator's infrastructure (§2D). | §6.1 hostnames change. |
| A9 | Ever One runs **one Tailscale tailnet per installation for all agent machines of all callers and tenants** (hosted: Ever's tailnet; self-hosted: the operator's own tailnet, §2D). Its name is the config key `TS_TAILNET`. The provisioner holds a Tailscale **OAuth client** (scopes `auth_keys`, `devices:core`) that may own `tag:agent-instance`, the per-tenant tags `tag:ai-p-<tenant short10>` (§2B; `p` for "provider", Ever Ops' word for a tenant) and `tag:quarantine`. Ever Ops' services join the same tailnet with their own tags; Ever Ops never holds the OAuth client. | — |
| A10 | **Instances reach OpenBao only through `bao-edge`** (an Ever One service; with Ever One's built-in secrets backend Ever One serves the same paths itself, §2D), the path-allowlisting reverse proxy of [`instance-agent-spec.md`](instance-agent-spec.md) (IA) §4.3, using per-instance cert-auth roles `instance-<id>` and the KV mount `kv-instances/<instance_id>/*` (IA Q-NEW-I1). This spec adds two lease items to that mount: `volume` (the LUKS key; VM guests only — gVisor `sandbox` pods get CSI encryption with a per-PVC key instead, §3.8) and `archive` (an age **public** recipient). The matching private identity is in an Ever One-only path that instances and Ever Ops cannot read. Items that belong to Ever Ops (GitHub tokens, the provider's MCP tool secrets, upload URLs) are not in this mount: the runtime leases them through Ever Ops' implementation of the Runtime API (`/v1/instance/secrets/lease {item: "mcp/<server>"}`, `/v1/instance/github/token`, `/v1/instance/uploads`; IA §4.2). The inference token is never leased there: the inference gateway mints it into `kv-instances/<id>/llm` (IG §3.1). | A broker in place of `bao-edge` would change only the transport. |
| A16 | **VM internals belong to IA.** Users, paths, systemd units, the model relay (`127.0.0.1:7781`), the environment scrubbing, the nftables/unbound egress mechanism, the enrollment protocol and the session attach are defined in IA §2–§4, §11 and §12. This spec owns what the image ships and what the provider gives each machine: firewall, network, disks, cloud-init, lifecycle, cost. Where this spec mentions a VM detail, IA wins on any conflict. | — |
| A11 | Services this spec relies on: OpenBao with KV v2 at `kv/` (or the built-in secrets backend, §2D); S3-compatible object storage; VictoriaMetrics + vmalert + Alertmanager (Alertmanager routes only alerts labelled `notify="email"`); Loki. On a Proxmox target, VM disks use the storage id in the per-target key `PVE_AGENT_STORAGE` (the examples write `ceph-vm`, a Ceph RBD storage); target verification checks the id with `GET /storage` (§2C). | — |
| A12 | Changes to Ever One's *own* infrastructure follow the installation's change process (backups first, nothing removed without approval), including setting up a target (the Proxmox pool, role, token and SDN zone, a Hetzner project, an agent Kubernetes cluster). Agent machines are **product cattle** (Q-NEW-P3): the servers in the platform Hetzner projects (and in any per-tenant project), the per-tenant `ever-one-t-*` sandboxes on the dedicated agent Kubernetes cluster (§3.8) and the VMs in a Proxmox target's agent pool. The provisioner creates them, and destroys them at engagement end (§7.8) or after 72 h hibernation (§7.4 H0–H1) **only after a verified workspace export** to object storage kept for the client's retention period (`retention_days`, 7–180, default 30), with a destroy audit row; no per-machine manual approval is needed. Machines that never held a client workspace (failed provisioning, eval runners) are destroyed without an export (`destroy_now`, §7.8), still audited. | — |
| A13 | **No VM-level backups** (no vzdump/PBS). On Proxmox, `snapshot` uses `qm snapshot`, an in-place RBD snapshot for rollback that is not a backup. Client data is retained only through the application export. | — |
| A14 | This document holds no prices. The cost job reads prices from the `/pricing` and `/server_types` endpoints. | — |
| A15 | Images use the Node 26 line. Every pinned version lives in `deploy/docker/agent-base/versions.lock.toml` and changes only by PR. | — |
| A17 | **Ever One is customer-blind.** It stores `tenant_id`, `client_id` and the caller's labels (for Ever Ops: engagement, team engagement, agent slug, tier) only as opaque values for isolation, quotas, placement policy and cost attribution (README §3). Client quotas, trial eligibility, engagement state, operator assignment and everything billable are the caller's (Ever Ops'); Ever One enforces only tenant quotas, target policy, target limits and its own capacity (§2C, §9.2). | — |
| A18 | **Callers.** Ever Ops is client #1 of the Provisioner API. The API is general from day one: Ever Apps hosting and Ever Zero agents call it next, each with its own client certificate, `caller` label and tenants, under the same quota and policy rules (§2A.1). | — |
| A19 | **Targets**: every place a machine can run is a configured *target* of a backend plugin (a Kubernetes cluster, a Hetzner project, a Proxmox cluster/pool, later a cloud account or an Ever Node pool). A target is owned by the platform (Ever's account) or by a tenant (the tenant's credentials); a per-tenant and per-client **target policy** chooses among them (§2C). | — |
| A20 | **Self-hosting**: everything in this spec runs in a self-hosted Ever One (compose or Kubernetes) with the operator's targets, credentials, tailnet and secrets backend (§2D). Target ids, pool names and other per-target values in this spec are examples. | — |
| A21 | **Runtimes**: the base image ships every runtime harness (Claude Code CLI and Agent SDK bridge, Codex, OpenClaw, OpenHands) enabled; a release selects one per agent (`agent.toml [runtime]`); the Ever Zero runtime is a reserved slot (§4.2, IA §6.10). | — |

---

## 1. Names, identifiers, labels

| Thing | Format | Example |
|---|---|---|
| Instance id | `ins_` + ULID (26 chars, as in IA §3.3); **minted by Ever Ops**, opaque to Ever One | `ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ` |
| Short id (hostnames) | last 10 chars of the ULID, lowercased | `m1n0p5k7az` |
| Machine id (Ever One) | `mch_` + ULID; **minted by Ever One** and returned to Ever Ops | one instance may own several machines over time (upgrade, hibernate) |
| Tenant / client ids; caller labels | the caller's ids, passed without prefix. Ever Ops: `tenant_id` = provider (`prv_`), `client_id` = customer org (`org_`), labels `engagement` and `team_engagement` (`eng_`), `agent`, `tier` | opaque to Ever One |
| Target id | `tgt_` + ULID, or a slug for platform targets (`hetzner-eu`, `hetzner-us`, `proxmox-1`, `k8s-<cluster>`) | §2C |
| Caller | registered name (`ever-ops`; later `ever-apps`, `ever-zero`) | §2A.1 |
| Provisioner job id | `pjob_` + ULID (§2A); one per Provisioner API request that starts work | returned in `202 Accepted` |
| Hostname / Hetzner server name / Tailscale hostname | `ag-<short10>`, never a client or agent name | `ag-m1n0p5k7az` |
| Data volume name | `agv-<short10>` | `agv-m1n0p5k7az` |
| Image version | `ever-agent-base-YYYY.MM[.N]` (`.N` = in-month security rebuild, from 1) | `ever-agent-base-2026.10`, `ever-agent-base-2026.10.1` |
| Enrollment token | `etie_` + base64url(32 random bytes) (IA §3.1) | stored as SHA-256 only |
| Inference gateway token | `etlp_` + base64url(32 random bytes) (IA §4.1); minted by the inference gateway (IG §3.1) | stored hashed by the inference gateway |
| Idempotency key | On the Provisioner API: the `Idempotency-Key` header, an **opaque string of 1–64 printable ASCII characters** chosen by the caller (Ever Ops sends `<its job_id>.<step>`; Ever One never parses it, §2A.2). Inside Ever One: step keys `<pjob_id>.<step>` (§3.3), on the provider as label `one.ever.co/idem` = first 26 chars of base32(sha256(key)) | `one.ever.co/idem=k3j4…` |

**Labels** (Hetzner: key ≤ 63, value ≤ 63, `[a-z0-9-_.]`; Kubernetes labels use the same keys; prefix from config `LABEL_PREFIX`, default `one.ever.co`) go on every server, VM, pod template, volume, PVC, snapshot and placement group. Every tenancy label comes from the Provisioner API request (§2A), never from a lookup:

| Label | Value |
|---|---|
| `one.ever.co/managed-by` | `ever-one-provisioner` |
| `one.ever.co/caller` | `ever-ops` (A18; other callers later) |
| `one.ever.co/env` | `prod` \| `stage` \| `dev` |
| `one.ever.co/role` | `agent-instance` \| `agent-volume` \| `agent-image` \| `agent-forensic` \| `eval-runner` |
| `one.ever.co/instance` | instance id without prefix |
| `one.ever.co/machine` | machine id without prefix |
| `one.ever.co/target` | target id (§2C) |
| `one.ever.co/tenant` | tenant id without prefix (Ever Ops: the provider id; opaque) |
| `one.ever.co/client` | client id without prefix (Ever Ops: the customer org id; opaque, never the name) |
| `one.ever.co/mode` | `production` \| `trial` \| `eval` |
| `one.ever.co/managed` | `true` \| `false`: whether the caller assigns a human operator (`true` = operated agent, `false` = automated agent); informational, nothing on the machine depends on it |
| `one.ever.co/isolation` | `sandbox` (a gVisor pod, Kubernetes only) \| `vm` (every VM guest: Hetzner, Proxmox, KubeVirt, other clouds) (§3.1, §3.8) |
| `one.ever.co/l-<key>` | one label per entry of `MachineSpec.labels`, opaque to Ever One (at most 8; keys `[a-z0-9-]` ≤ 40 chars; values per the backend's charset). Ever Ops sends `l-engagement` (engagement id), `l-team-engagement` (only for team members, §7.10), `l-agent` (agent slug, e.g. `juno-caldris`) and `l-tier` (`engineer` \| `senior` \| `lead` \| `specialist`) |
| `one.ever.co/image-version` | `2026.10` |
| `one.ever.co/cost-center` | `agents` |
| `one.ever.co/idem` | see above |

**Proxmox tags** (only `[a-z0-9_-]`): `ever-agent`, `env-<env>`, `ins-<short10>`, `prv-<tenant short10>`, `cus-<client short10>`, `tme-<short10 of l-team-engagement>` when present, `tgt-<target slug>`, `img-2026-10`.
Structured metadata (every label above) goes into the VM `description` as one JSON line prefixed `ever-agent:`.

**Tailscale device tags** carry the tenant too: `tag:agent-instance` plus `tag:ai-p-<tenant short10>` (§2B, §6.1). Clients are never encoded in tailnet tags (tag count and privacy); per-client separation on the tailnet is "no instance-to-instance traffic at all".

---

## 2. Architecture

```
 caller: Ever Ops (ever-co/ops)                    Ever One (ever-co/one)                      target (§2C)
 ┌──────────────────────────────────┐  Provisioner ┌──────────────────────────────────┐ hcloud / PVE ┌──────────────────────────┐
 │ engagement + instance.* jobs     │  API (mTLS,  │ provisioner: machine.* jobs      │─────────────►│ server/VM + data volume  │
 │ (customer quota, release, token, │──tailnet)───►│  └─ dyn Provisioner (§3)         │              │ cloud-init (token only)  │
 │  routes, operator, approvals)    │◄──events─────│ Tailscale API (keys, tags)       │              └────────────┬─────────────┘
 └───────────────┬──────────────────┘              │ OpenBao: Instance CA, roles, KV  │                           │ boots
                 │                                 │ cost accrual, reconcile, images  │                           ▼
 ┌───────────────┴──────────────────┐  :issue-     └──────────────────────────────────┘              ┌──────────────────────────┐
 │ Runtime API (instance-api):      │  identity    ┌──────────────────────────────────┐              │ ever-instance-agent      │
 │  POST /v1/instance/enroll (public│─────────────►│ bao-edge · Loki (tag:platform)   │◄═ tailnet ══│  (agent runtime, IA)     │
 │  1 call) · link · meter · diary ·│              │ inference-gateway                │◄═ tailnet ══│ nftables + unbound egress│
 │  secret lease · session broker   │◄═══════════════════ tailnet (mTLS) ═══════════════════════════│ ever-works-node, vector  │
 │ connector gateway (tag:gateway)  │              │ vmagent scrape (tag:monitoring)  │═══ tailnet ═►│ tailscaled (no inbound)  │
 └──────────────────────────────────┘              └──────────────────────────────────┘              └──────────────────────────┘
```

Ever Ops (or any caller) decides **what** runs for **whom** (engagement, customer quota, release,
operator, routes) and asks Ever One for a machine; Ever One decides **where and how** it runs (the
target within the tenant's and client's target policy, location, size, image, network, keys, cost) and
reports machine events back. The target box is whichever backend the policy chose: a Kubernetes
cluster (§3.8), a Hetzner project (§3.5), a Proxmox cluster (§3.6), later another cloud (§3.9) or Ever
Nodes (§3.7). The runtime on the machine talks
to both: to Ever Ops through the Runtime API (IA §7, §9), to Ever One through bao-edge, the
inference gateway and log shipping.

---

## 2A. The Provisioner API (caller → Ever One; Ever Ops is client #1)

This is the contract of [`../README.md`](../README.md) §2 ("Provisioner API"), written out; this table
is the contract. It is a **general Ever One platform API** with tenant,
quota and target-policy semantics, and the **only** way a caller changes machines; the trait of §3 and
the jobs of §7 sit behind it. Nothing in it is specific to Ever Ops: Ever Ops' concepts travel as
`tenant_id`, `client_id`, `group_id` and opaque labels (§2A.6).

**Contract ownership.** Ever One owns every contract between a caller, the machine
and Ever One. Each is defined in exactly one place; Ever Ops' API documentation only points here and
lists which Ever Ops job calls what:

| Contract | Between | Defined in (authoritative) | Served by |
|---|---|---|---|
| **Provisioner API** | caller (Ever Ops) → Ever One | this section, §2A.3 (OpenAPI `crates/plugins/provisioner/openapi.yaml`) | Ever One `provisioner` (`tag:provisioner-api`) |
| **Instance link** (Runtime API `/v1/instance/*`: `enroll`, the `/link` WebSocket and its frame catalogue, `/meter-events`, `/uploads`, `/github/token`, `/cert/renew`, `/secrets/lease`) | runtime → its controller | [IA](instance-agent-spec.md) §0A, §3.3 (enrollment), §7.1 (frames), §9.1 (meter events); types in `crates/contracts/instance-proto` | the controller — Ever Ops for Ever Ops instances: enrollment at `https://ops-instance.ever.co` (public), everything else at `instance-api` on the tailnet (`tag:runtime-api`) |
| **Inference API** | caller → Ever One (control), runtime → Ever One (model calls) | [IG](inference-gateway-spec.md) §3.2 (control) and §3.1 (instance-facing) | Ever One `inference-gateway` |

### 2A.1 Transport, identity, versioning

| Item | Value |
|---|---|
| Endpoint | `https://provisioner.<TS_TAILNET>.ts.net/v1/…` (Tailscale tag `tag:provisioner-api`, Ever One). Not on the public internet, not reachable from instances (§6.2). |
| Caller authentication | mTLS with a client certificate issued by Ever One's caller CA (`pki_callers`), URI SAN `spiffe://one.ever.co/caller/<caller>/<env>` (Ever Ops: `caller/ever-ops/prod`), 30-day TTL, renewed at ⅔; plus the tailnet source check (`tailscale whois` = a device with the caller's registered tag, `tag:ever-ops` for Ever Ops). Each caller has a `caller` label stamped on everything it creates (A18). |
| Callers and tenants | Callers are registered by Ever One staff (or the self-hosting operator): `callers(caller, cert_identity, tailnet_tag, event_endpoint, runtime_api_public_url, enrollment_signing_key, scopes)`. A caller creates its tenants (`PUT /v1/tenants/{tenant_id}/quota`) and only ever sees its own: tenant ids are caller-scoped (`(caller, tenant_id)`), and naming another caller's tenant answers `404`. Every mutating call names exactly one tenant. |
| Quotas and policy | per-tenant quotas (§9.2) and the tenant/client target policy (§2C) are evaluated on every call that places or resumes a machine, independently of what the caller already checked. |
| Versioning | path-versioned (`/v1`). Additive changes only within a version; a breaking change ships as `/v2`, and both are served for ≥ 90 days. The OpenAPI document `crates/plugins/provisioner/openapi.yaml` is a release artefact; Ever Ops generates its client from it. |
| Errors | `application/problem+json` with `code`, `retryable` and, where listed, `scope` or `reason`. The one mapping from `ProvisionError` and the API's own checks to HTTP status and `code` is the table in §3.4; asynchronous failures carry the same `code` in `machine.failed {step, code}` (§2A.4). |
| Rate limit | 20 requests/s per caller (burst 100) and 10 requests/s per tenant; `POST /v1/batches` counts as one request. |
| Audit | every mutating call writes an Ever One audit row (`caller`, `idempotency_key`, method, machine/instance ids, labels, result); Ever Ops keeps its own audit of why it called. |

### 2A.2 Idempotency and jobs

- Every mutating request carries an `Idempotency-Key`: an opaque string of 1–64 printable ASCII
  characters chosen by the caller (Ever Ops sends `<its job_id>.<step>`); Ever One compares it byte for
  byte and never parses it. The provisioner stores `(caller, key) → request_hash, pjob_id, response`
  for 30 days. Same key + same
  body → the same response, including the same `pjob_id`; same key + different body → `409
  idempotency_mismatch` (a bug; Ever Ops does not retry it).
- Work that touches a provider returns `202 Accepted {pjob_id, machine_id, state}` at once; progress
  arrives as events (§2A.4) and through `GET /v1/jobs/{pjob_id}` (steps, attempts, last error).
- The provisioner's own step keys are `<pjob_id>.<step>` (§3.3), so an Ever Ops retry never duplicates a
  provider call.
- Ever Ops must not run two lifecycle requests for one machine at once; the provisioner enforces it
  anyway with `machine_locks` (§7.2) and answers `409 conflict` with the running `pjob_id`.

### 2A.3 Resources and endpoints

| Method and path | Purpose | Body → response | Runs (this spec) |
|---|---|---|---|
| `POST /v1/machines` | create a machine for one Ever Ops instance | `MachineSpec` → `202 {machine_id, pjob_id, state:"creating"}` | `machine.provision` (§7.3 P1, P3–P6, P13) |
| `GET /v1/machines/{machine_id}` | current view | → `MachineView` | `status()` + DB |
| `GET /v1/machines?instance_id=&tenant_id=&client_id=&group_id=&label=<key>:<value>&target_id=&state=&cursor=` | list by tenancy and labels (`group_id` = a batch's group; Ever Ops: `label=engagement:<id>` or `group_id=<team engagement>`) | → page of `MachineView` | DB (labels indexed) |
| `POST /v1/machines/{id}:start` | power on a stopped machine | `{}` → 202 | §7.5 R2a |
| `POST /v1/machines/{id}:stop` | power off **after Ever Ops drained the runtime** | `{mode: graceful\|force, timeout_s: 90}` → 202 | §7.4 S6 |
| `POST /v1/machines/{id}:hibernate` | VM backends: delete the server, keep the encrypted volume; refused (`423 protected`) unless a verified export of the instance newer than its last `running` period exists. **Kubernetes: hibernate = stop** (compute scaled to zero, PVC kept bound, nothing destroyed, so `export_id` is optional; sub-state `hibernated` for reporting, §3.8) | `{export_id}` → 202 | §7.4 H0–H1 |
| `POST /v1/machines/{id}:resume` | stopped → start; hibernated → recreate with the pinned image and reattach the volume (new `machine_id`, same `instance_id`) | `{enrollment: {token, expires_at}}` (only for hibernated) → 202 `{machine_id}` | §7.5 R2a / R2b |
| `POST /v1/machines/{id}:snapshot` | provider snapshot | `{kind: root\|forensic, reason, retention_days}` → 202 | §7.6 root / forensic |
| `POST /v1/machines/{id}/exports` | open a `data_export`: presigned multipart upload into Ever One's archive bucket; always encrypted to the instance's own archive recipient | `{reason: offboarding\|hibernate\|safety\|incident\|trial_end, retention_days}` (`retention_days`: the engagement's 7–180 for offboarding and hibernation exports; 7 for safety exports) → `{export_id, upload: {urls[], part_size, expires_at}, retention_until}` | §7.6 E1 |
| `POST /v1/exports/{export_id}:complete` | the runtime finished uploading; Ever One **fully verifies** it (stream-decrypt, `tar -t`, file count and bytes against the manifest, its own checksum, §7.6 E3) | `{manifest}` → 202 → event `export.verified\|failed` | §7.6 E3–E4 |
| `GET /v1/exports/{export_id}` | one export | → `ExportView` (§7.6) | DB |
| `GET /v1/instances/{instance_id}/exports?state=` | every export of an instance, newest first | → `[ExportView]` | DB |
| `POST /v1/exports/{export_id}:handover` | customer copy: Ever One decrypts the verified export with the instance identity and **re-encrypts it to the given age public key** (never plaintext) | `{age_recipient, recipient_kind: customer\|caller_held, ttl_h: 72}` → `{handover_id, url (presigned GET of the re-encrypted object), expires_at}`; `customer` = the key the customer registered in Ever Ops at activation; `caller_held` = Ever Ops' per-customer key (fallback), which Ever Ops decrypts on download behind a 72 h, audited link | §7.8 D3 |
| `PUT /v1/instances/{instance_id}/legal-hold` | set or lift a legal hold on every export and key of the instance; while set, no wipe runs (neither the caller's nor Ever One's own retention enforcement, §7.8) | `{legal_hold: bool, reason, case_ref}` → `200 {legal_hold, set_by, set_at}` (audited) | §7.8 |
| `POST /v1/machines/{id}:upgrade-image` | blue/green image move, after Ever Ops drained it inside the window | `{target_image_version, enrollment: {token, expires_at}}` → 202 `{new_machine_id}` | §7.7 U3–U6, U8 |
| `POST /v1/machines/{id}:cutover` | confirm the new machine (Ever Ops has re-pointed routes and the Fleet node) | `{}` → 202 | §7.7 U7 (machine part) |
| `POST /v1/machines/{id}:resize` | machine size or volume growth | `{size_class}` or `{volume_gb}` → 202 | `resize()` |
| `POST /v1/machines/{id}:quarantine` | kill switch `isolate` | `{reason, incident_id}` → 202 | §6.2 tag swap + `isolate_network(Quarantine)` (§3.1, per backend) |
| `PUT /v1/machines/{id}/egress` | re-apply the provider-edge egress allowlist after the caller changed the agent or client sets (Ever Ops sends it together with `config.update.egress_allow`, IA §7.1) | `{egress_allow}` (as in `MachineSpec`) → 202 | `isolate_network(Allowlisted)` (§3.1) |
| `POST /v1/machines/{id}:issue-identity` | **called by Ever Ops' enroll handler** after it consumed the enrollment token (the enrollment request and response are defined in IA §3.3) | `{csr, provider_server_id, source_ip, image_version, boot_id, host_facts, reenroll: false}` → `{client_cert, ca_chain, tailscale_auth_key, bao_role, volume {device_hint?, encryption: luks\|csi}, endpoints {bao_edge, inference, loki}, telemetry}` | §5.4, §7.3 P6 |
| `POST /v1/machines/{id}:renew-identity` | cert renewal relayed from the Runtime API (`/v1/instance/cert/renew`) | `{csr, current_serial, rotate_nonce?}` → `{client_cert, ca_chain}` | IA §3.4 |
| `POST /v1/machines/{id}:rotate-identity` | forced rotation (IA §3.4) | `{reason}` → `{rotate_nonce}` | IA §3.4 steps 1–3 |
| `POST /v1/machines/{id}:revoke` | identity-level kill switch (IA §3.5) | `{reason}` → 202 | IA §3.5; `isolate_network(DenyAll)` (§3.1) |
| `POST /v1/machines/{id}:destroy` | delete compute and volume: in `archive` mode only once the named export is `verified` (else `423 protected`); `destroy_now` only for a machine that never held a client workspace (reasons `ProvisionFailed`, `EvalRunner`); in prod an `archive` destroy carries **two `approval_refs` from two different subjects** (else `423 protected {reason: second_approval_required}`); every destroy writes a destroy audit row (§7.8) | `{reason, approval_refs[], export_id?, mode: archive\|destroy_now}` → 202 | §7.8 D5 (machine part), D6 |
| `POST /v1/instances/{instance_id}:wipe` | crypto-shred and verify; refused (`423 protected {reason: legal_hold}`) while a legal hold is set; before the exports' `retention_until`, in prod, only with two `approval_refs` (early deletion). Ever One also wipes **on its own** at `retention_until` + 7 days (§7.8) | `{approval_refs[]?}` → 202 → event `wipe.completed {report, initiated_by: caller\|retention}` | §7.8 W2, W3, W5; §8.5 |
| `POST /v1/batches` | group fan-out (Ever Ops: a team): n machines in one request | `{group_id, mode: all_or_nothing\|best_effort, same_target: true, items: [MachineSpec]}` → 202 `{batch_id, machines[]}` | §7.10 |
| `GET /v1/batches/{batch_id}` | per-member readiness | → `{state, members[{instance_id, machine_id, state, step, error?}]}` | §7.10 |
| `GET /v1/events?after=<cursor>&wait=30` | event stream (long-poll; also pushed, below) | → `{events[], cursor}` | §2A.4 |
| `GET /v1/capacity?tenant_id=&client_id=&mode=&residency=&size_class=&backend=&target_id=` | can a machine be placed, where, and how much tenant quota is left | → `{candidates: [{target_id, backend, CapacityReport, est_cost_eur_hour}], chosen_target_id, tenant_quota {limit, used}}` | `capacity()` per candidate + §2C + §9.2 |
| `GET /v1/tenants/{tenant_id}/quota`, `PUT …/quota` | per-tenant quotas (set by the caller's staff; Ever Ops staff through Ever Ops admin); the first `PUT` creates the tenant | `TenantQuota` | §9.2 |
| `GET /v1/tenants/{tenant_id}/target-policy`, `PUT …/target-policy` | the tenant's target policy | `TargetPolicy` (versioned) | §2C |
| `GET /v1/tenants/{tenant_id}/clients/{client_id}/target-policy`, `PUT …` | a client's narrowing policy (residency, regions, backends) | `TargetPolicy` | §2C |
| `GET /v1/tenants/{tenant_id}/targets` | the targets the tenant may use (platform targets that admit it + its own) | → `[TargetView]` (credentials never included) | §2C |
| `PUT /v1/tenants/{tenant_id}/targets/{target_id}` | register or update a **tenant-owned** target (credentials write-only) | `TargetSpec` (§2C) → `200 TargetView` | §2C |
| `POST /v1/tenants/{tenant_id}/targets/{target_id}:verify` | connectivity, permission and isolation probes | → `VerifyReport` (§2C) | `verify()` (§3.1), §3.8 |
| `POST /v1/tenants/{tenant_id}/targets/{target_id}:drain` / `:disable` | stop new placements; `disable` is refused while machines exist (targets are never deleted with machines on them) | → `200` | §2C |
| `GET /v1/cost-report?from=&to=&period=hour\|day\|month&group_by=tenant\|client\|group\|instance\|target\|backend\|mode\|label:<key>&tenant_id=&format=json\|csv` | machine cost + inference cost (from the IG statement), at cost, per group | → `CostReportRow[]` (or CSV) | §9.3 |
| `GET /v1/tenants/{tenant_id}/cost-statements?period=YYYY-MM` | the monthly, signed statement used for the at-cost pass-through — **the only Ever One document the caller books** (§9.3) | → `CostStatement` | §9.3 |
| `GET /v1/images?channel=` | image versions and channels Ever Ops may pin | → `[{version, channel, created_at, supported_until}]` | §4.7 |
| `GET /v1/runtime-releases` | agent-runtime binary versions, download URLs (presigned), signatures and the open rollout stage (canary / 10 % / 100 %) | → `[{version, url, sha256, minisig, stage, open_since}]` | IA §10.3, IA Q-NEW-I10 |
| `POST /v1/machines/{id}:rejoin` | deliver a fresh enrollment token to a machine that lost its identity on reboot or (Kubernetes) pod restart (IA Q-NEW-I7) | `{enrollment: {token, expires_at}}` → 202 | `deliver_enrollment()` (§3.1); IA §3.3 |

`MachineSpec` (request body of `POST /v1/machines`, and each batch item):

```json
{ "instance_id": "ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ",
  "tenant_id": "01jb…",                       // Ever Ops: the provider id
  "client_id": "01jc…",                       // Ever Ops: the customer org id
  "labels": { "engagement": "01jd…", "team_engagement": null, "agent": "juno-caldris", "tier": "senior" },  // opaque, ≤ 8
  "managed": true,                            // informational; true = operated agent, false = automated agent
  "mode": "production",                       // production | trial | eval
  "residency": "eu",                          // §8.6 code; the caller takes it from its client
  "backend": "auto",                          // auto | k8s | hetzner | proxmox | nodes (§3.7) | <cloud> (§3.9); auto = target policy (§2C)
  "target_id": null,                          // optional: one target the policy allows
  "machine": { "size_class": null, "disk_gb": 80, "egress_profile": ["registries-extra", "browsers"],
               "isolation": "sandbox" },      // "sandbox" (default) | "vm": the release needs a VM guest (OpenClaw, OpenHands: rootless Docker, IA §6.9); §2C step 1, §3.8
  "egress_allow": { "version": 12, "hosts": ["staging.acme.example"], "signature": "<Ed25519, the caller's egress-policy key>" },
                                              // the caller's agent and client sets (§6.3); Ever One adds its base sets and egress_profile
  "image": { "channel": "stable", "version": null },
  "enrollment": { "token": "etie_…", "expires_at": "2026-10-24T10:15:00Z" } }
```

- `enrollment.token` is **write-only**: the provisioner renders it into user-data (§5.1), writes it
  through the guest agent (§5.3) or into a short-lived Secret (§3.8) and never stores, logs or returns
  it (request logging redacts the field). The caller minted it and keeps only its hash (IA §3.1).
- `size_class: null` means "default for the tier" (§9.1; the tier comes from the caller, Ever Ops passes
  it as a label and as `size_class` when it differs); `machine.*` comes from the agent manifest's
  `[machine]` table, which Ever Ops reads from the release.
- `egress_allow` is verified against the caller's registered egress-policy public key before use; the
  provider edge enforces it where the backend can filter by name (Kubernetes `toFQDNs`, §3.8) and the
  guest enforces it everywhere (§6.3). Changes later go through `PUT /v1/machines/{id}/egress`.
- Nothing in the body names a customer, an agent persona or a repo; labels are slugs and ids only. The
  one exception is the client set of `egress_allow` (hosts the customer approved, e.g. a staging URL):
  Ever One keeps it only inside the machine's network-policy object and the guest's signed policy,
  never in labels, logs, events or reports.

`MachineView`: `{machine_id, instance_id, tenant_id, client_id, labels, managed, mode, target_id, backend (k8s|hetzner|proxmox|nodes|<cloud>), isolation (sandbox on a gVisor pod; vm on every VM guest), provider_server_id (server id, VMID or object UID), location, size_name, image_version,
state: creating|running|stopped|hibernated|deleted|quarantined|failed, tailnet {device_id, ip, tags},
volume {id, size_gb}, identity {serial, expires_at}, labels, created_at, est_cost_eur_hour}`.

### 2A.4 Events (Ever One → caller; the reactions shown are Ever Ops')

Delivered at least once, ordered per machine, envelope
`{id, type, at, machine_id, instance_id, tenant_id, client_id, target_id, pjob_id?, batch_id?, labels, data}`; the caller dedupes on `id`.
Delivery: pushed to the caller's registered event endpoint (Ever Ops: `POST /internal/platform-events`; mTLS, same caller identity in reverse,
signed with the provisioner's Ed25519 key) **and** readable through `GET /v1/events` so a missed push is
recovered by cursor.

| Event | When | Ever Ops reaction (its specs) |
|---|---|---|
| `machine.creating` | P4 issued | instance stays `provisioning` |
| `machine.running` | provider reports `Running` (P4 done); `data.provider_server_id`, `data.ipv4` | Ever Ops binds its enrollment token to the server id and source IP (§7.3 P5) |
| `machine.identity_issued` | `:issue-identity` succeeded | instance → `enrolling` |
| `machine.ready` | provider running **and** identity issued **and** tailnet device online with the right tags **and** bao-edge saw the role's first login and `volume` read | Ever Ops waits for the runtime's `instance.ready` (release + smoke eval) before the instance is `ready` |
| `machine.failed` | a provisioning or lifecycle job ended `failed` after compensation; `data {step, code}` | instance → `failed`, needs-a-look `provision_failed` |
| `machine.unhealthy` | reconciliation (§7.9): `provider_off`, `provider_missing`, `tailnet_offline`, `scrape_down`, `disk_high` | Ever Ops correlates with its heartbeat; may pause or fail the instance |
| `machine.stopped` / `machine.started` | S6 / R2a done | instance `paused`/`suspended` → resumes |
| `machine.hibernated` | H1 done | sub-state shown in the console |
| `machine.resumed` | R2b done (new `machine_id`) | Ever Ops expects a re-enroll |
| `machine.quarantined` | tag swapped | incident flow |
| `machine.image_drift` | §7.9 | needs-a-look; schedule `:upgrade-image` in the window |
| `machine.destroyed` | D6 done, provider 404 confirmed; `data {export_id, audit_id}` | instance → `archiving` (Ever Ops) |
| `export.verified` / `export.failed` | E3; `data {export_id, file_count, bytes, sha256_ciphertext, sha256_tar, retention_until}` (Ever One's own figures) or `{export_id, check}` | Ever Ops records the snapshot; D6 may proceed |
| `export.handover_ready` | `:handover` re-encryption done; `data {export_id, handover_id, recipient_kind, expires_at}` | Ever Ops shows or relays the download link |
| `wipe.completed` | §8.5 report signed; `data {report, initiated_by: caller\|retention}` | Ever Ops stores the `WipeReport`, instance → `destroyed`, e-mails the customer owner (also when Ever One's own retention enforcement ran it) |
| `batch.member_ready` / `batch.ready` / `batch.partial` / `batch.failed` | §7.10 | team readiness per member |
| `quota.warning` | tenant, target or project usage ≥ 80 % | Ever Ops staff alert |
| `target.degraded` / `target.recovered` | a target's `:verify` or health check fails / passes again; `data {target_id, check}` | Ever Ops shows "cannot provision on <target>" to the tenant's admins; policy may fall back to another candidate |
| `cost.statement_closed` | a tenant's monthly `CostStatement` closed (§9.3) | Ever Ops builds the provider's pass-through lines |

### 2A.5 What the Provisioner API does not do

It never drains a runtime (the caller does that over the link before `:stop`, `:hibernate`,
`:upgrade-image` or `:destroy`), never checks client quotas, trials, payment or approvals (the caller
passes `approval_refs` so that prod destroys are traceable, and Ever One checks only that a prod archive
destroy or early wipe carries two distinct ones, §3.2), never chooses a release, never
talks to the customer's tools, and never sees a customer's name, an operator or a price. It never
treats `managed` differently.

### 2A.6 Ever Ops as client #1 (mapping)

The contract carries only Ever One concepts; this is how Ever Ops fills them (other callers publish their
own mapping; the inference gateway uses the same mapping, IG §3.3):

| Contract field | Ever One meaning | Ever Ops fills it with |
|---|---|---|
| `caller` | the API client (from its certificate) | `ever-ops` |
| `tenant_id` | isolation, quota, target-policy and statement unit | the Ever Ops provider id; caller-scoped, not linked to an Ever One workspace (IG proxy-8) |
| `client_id` | a tenant's customer: residency, client target policy, client quotas on Ever Ops' side | the Ever Ops customer org id |
| `group_id` (batches) | a set of machines provisioned and reported together | the team engagement id |
| `labels` | opaque grouping and filter keys | `engagement`, `team_engagement`, `agent`, `tier` |
| `managed` | informational | the agent's `managed` flag (`true` = operated, `false` = automated) |
| `mode` | production / trial / eval | the instance's mode |
| `machine.isolation` | `sandbox` (default) or a VM guest | `vm` when the pinned release's runtime needs rootless Docker (OpenClaw, OpenHands), otherwise `sandbox` |
| `egress_allow` | signed caller sets for the provider edge | the agent sets from the release manifest plus the engagement's approved client set, signed with Ever Ops' egress-policy key |
| `approval_refs` | traceability of prod destroys | Ever Ops approval ids: the offboarding request plus a second person's confirmation (the lead operator, or the provider's admin for an automated instance) |
| target policy | where machines may run | the provider's settings in the provider portal (tenant) and the customer's residency, data terms and VM-isolation requirement (client) |

---

## 2B. Tenancy: tenants (Ever Ops providers), clients, groups

Ever One serves every caller's tenants from the same services. Isolation is by **labels plus
enforcement at each layer**, not by trusting the caller's request:

| Layer | Per tenant | Per client | Per instance |
|---|---|---|---|
| Labels (§1) | `one.ever.co/tenant` (+ `caller`) on every resource | `one.ever.co/client` | `instance`, `machine`, `target` |
| Target | the tenant's **target policy** (§2C); platform targets shared by label (Hetzner project per env, Proxmox pool), a **per-tenant namespace** on Kubernetes (§3.8), a dedicated Hetzner project or a tenant-owned target on request (Q-NEW-P15, §2C) | the client's target policy (narrows residency, regions, backends) | `backend` / `target_id` in the request, within policy |
| Placement group (§3.5) | — | spread group `pg-<tenant short10>-<client short10>[-n]` (Hetzner) | one machine |
| Network edge | `ever-agent-default` firewall (Hetzner), the `ever-agent` security group (Proxmox), default-deny NetworkPolicies per tenant namespace (Kubernetes) | — | deny-all on revoke |
| Tailnet (§6) | tag `tag:ai-p-<tenant short10>`; operator SSH only from that tenant's group, and only for tenants allowed direct SSH (`direct_ssh`, default `false`; the others through Ever Ops' session broker) | — | no instance reaches another instance, whatever the tenant |
| Secrets backend (§8.2, IA §4.3) | — | — | role `instance-<id>`, `kv-instances/<id>/*`; nothing tenant-wide is readable by an instance |
| Archive bucket (§8.4) | object prefix `<tenant_id>/` | `<tenant_id>/<client_id>/` | `…/<instance_id>/`, per-instance age key |
| Inference (IG §4) | tenant policy layer (allowed model providers/models, price caps) | client policy layer | instance budget and routing |
| Quotas (§9.2) | **enforced here** (and target limits) | enforced by the caller | — |
| Cost (§9.3) | report and monthly statement per tenant | per client | per instance |
| Images (§4) | one shared base image; a tenant's own content reaches a machine only as the release bundle the caller delivers | — | pinned image version |

Rules:

1. The provisioner **rejects** a request without `tenant_id`, or without `client_id` (and, for Ever Ops,
   the `engagement` label) for `mode=production|trial` (`422 invalid_request`).
2. A machine's tenancy (`caller`, `tenant_id`, `client_id`) is **immutable**; moving an instance to
   another tenant or client is a new instance. Caller labels are immutable too.
3. Every list, event and cost query can be filtered by tenant; Ever Ops' provider-scoped views use that
   filter, and Ever One's staff views show tenant ids, never names.
4. A tenant is onboarded on Ever One by its caller calling `PUT /v1/tenants/{id}/quota` and
   `PUT /v1/tenants/{id}/target-policy` (the first call creates the tenant row, the tag
   `tag:ai-p-<short10>` in the tailnet policy through the policy CI of §6.2, and, if direct SSH is
   granted, the group `group:ops-p-<short10>`). Without a target policy the tenant gets the platform
   default policy (§2C), which never includes Proxmox or Nodes.
5. `managed` is never an isolation input: operated and automated instances of a tenant share every
   control above.

## 2C. Targets and target policy

A **target** is one configured place where machines can run: an instance of a backend plugin with its
own credentials, locations and limits. Backends are code (plugins, §3); targets are data.

| Field (`TargetView`) | Meaning |
|---|---|
| `target_id` | `tgt_` + ULID, or a slug for platform targets (`hetzner-eu`, `hetzner-us`, `proxmox-1`, `k8s-<cluster>`) |
| `backend` | `k8s` \| `hetzner` \| `proxmox` \| `nodes` \| `<cloud>` (§3.9): the plugin that drives it |
| `owner` | `platform` (Ever's account on the hosted installation; the operator's on a self-hosted one) or `tenant` (`owner_tenant_id`: the tenant's own account, cluster or hardware) |
| `credentials_ref` | address in the secrets backend, `kv/ever-one/<env>/targets/<target_id>`; write-only through the API, never returned or logged. Maps to `Credentials::Platform` (platform targets) and `Credentials::Token` (tenant targets) of Ever One's `crates/contracts/cloud` |
| `locations[]`, `residency_codes[]` | where it runs and which §8.6 residency codes it may serve (declared for tenant targets; verified by `:verify` where the backend reports location) |
| `isolation_modes` | Kubernetes only: the modes the cluster offers, recorded by `:verify` — `sandbox` (a gVisor `RuntimeClass`, required on every Kubernetes target; the default) and `vm` (only where KubeVirt is installed) (§3.8) |
| `admits` | which tenants may use it: platform targets list tenant ids or `all`; a tenant target admits only its owner (optionally only some of its clients) |
| `limits` | max machines, running machines, vCPU, concurrent provisioning jobs on this target (e.g. `proxmox-1`: 6 machines) |
| `cost_model` | `provider_pricing` (Hetzner `/pricing`, a cloud's price API), `rate_card` (`{eur_per_vcpu_hour, eur_per_gb_ram_hour, eur_per_gb_disk_month, eur_per_ipv4_month}` for Kubernetes, Proxmox and self-hosted hardware) or `tenant_paid` (a tenant-owned target whose cost the tenant pays directly) |
| `state` | `active` \| `draining` (no new machines) \| `disabled`; `verified_at`, `last_verify_report` |

**Platform targets** (hosted Ever One) are configured per installation, for example `hetzner-eu` and
`hetzner-us` (Hetzner projects, §3.5, §8.6), `proxmox-1` (a Proxmox pool, §3.6) and the Kubernetes
target `k8s-agents` **on the dedicated agent cluster only** (§3.8; never a cluster that runs the
installation's own services — Q-NEW-P22). An installation without a dedicated agent cluster has no
Kubernetes platform target; tenants may still register their own clusters.

**Target policy** — one per tenant (`PUT /v1/tenants/{tenant_id}/target-policy`) and optionally one per
client (`PUT /v1/tenants/{tenant_id}/clients/{client_id}/target-policy`), set by the caller (Ever Ops: the
provider's admins or Ever Ops staff for the tenant; the customer's residency and data terms for the
client); versioned and audited with the caller's human subject:

```json
{ "allowed_backends": ["hetzner", "k8s", "proxmox"],
  "allowed_targets": null,                     // optional allowlist of target ids; null = every target that admits the tenant
  "default_backend": "hetzner",
  "default_target": null,
  "regions": ["eu-central", "eu-north"],       // location groups of §8.6
  "residency": ["eu", "eu-de", "eu-strict"],   // residency codes the tenant/client may request
  "cost_ceiling": { "eur_per_machine_hour": 0.10, "eur_per_month": 2000 },
  "k8s_isolation": "sandbox",                  // sandbox (gVisor pod, default) | vm (KubeVirt VM, or a VM backend)
  "mode_overrides": { "trial": { "default_backend": "proxmox", "default_target": "proxmox-1" },
                      "eval":  { "allowed_backends": ["hetzner", "proxmox"] } },
  "version": 7 }
```

The **platform default policy** (a tenant without its own): `allowed_backends: ["hetzner"]`,
`default_backend: "hetzner"`, every residency the platform targets serve, no cost ceiling,
`k8s_isolation: "sandbox"`.

**Evaluation** (by the Provisioner API on `POST /v1/machines`, `/v1/batches`, `:resume` of a hibernated
machine, `:upgrade-image`, and by `GET /v1/capacity`):

1. **Effective policy** = platform default ∩ tenant policy ∩ client policy: a client policy can only
   narrow (fewer backends, targets, regions, residencies; lower ceilings; `vm` instead of `sandbox`,
   never the reverse). Then each layer's `mode_overrides[mode]` applies; an override may change
   defaults but never widen an allowed set. The **effective isolation** is `vm` if the policy says
   `k8s_isolation: vm` or the request says `machine.isolation: "vm"`, else `sandbox`.
2. **Candidates** = `active` targets that admit the tenant, whose backend is in `allowed_backends` (and
   id in `allowed_targets` if set), that serve the request's `residency` within `regions`, whose limits
   are not reached, and whose backend supports the request (size class, the Nodes rules of §3.7, the
   isolation rules of §3.8: with effective isolation `vm`, a Kubernetes target is a candidate only if
   its `isolation_modes` include `vm`; Hetzner, Proxmox and cloud targets are VMs by construction). No
   candidate because of isolation → `422 policy_denied {reason: isolation}`.
3. An explicit `backend` or `target_id` in the request must name a candidate, else `422 policy_denied`.
4. `backend: auto` orders the candidates: `default_target`, then targets of `default_backend`, then the
   lowest estimated hourly cost for the size (§9.1, the target's cost model through `price()`, §3.1), then the most free
   capacity; ties by target id.
5. The first candidate whose `capacity()` admits the machine **and** whose estimated cost is within
   `cost_ceiling.eur_per_machine_hour` (and keeps the tenant's month-to-date machine cost under
   `eur_per_month`, §9.3) is chosen. None → `503 capacity_unavailable` (capacity) or
   `422 policy_denied {reason: cost_ceiling}`.
6. The chosen target is stamped on the machine (`one.ever.co/target`) and is **sticky**: a resume after
   hibernation and an image upgrade stay on it unless it is `draining`/`disabled`; then step 4 runs
   again among targets of the same backend in the same residency, and a move to another backend is an
   export + new machine that the caller requests explicitly (Q-NEW-P23).

No placement rule is hard-coded. "Trials on the Proxmox pool" is one tenant's
`mode_overrides.trial`; "EU Hetzner only", "our own Kubernetes cluster" or "VM isolation for every
agent" (`k8s_isolation: vm`) are other tenants' policies. Policy changes never move running machines.

**Tenant-owned targets.** `PUT /v1/tenants/{tenant_id}/targets/{target_id}` registers a tenant's own
Kubernetes cluster, Hetzner project, Proxmox cluster or (later) cloud account, with write-only
credentials holding the minimum permissions of §3.5, §3.6 or §3.8 (the API refuses credentials it can
see are broader, e.g. a cluster-admin kubeconfig). `:verify` runs before first use and daily: API
reachability, positive and negative permission probes, the backend's isolation probes (AT-10 on Proxmox,
the §3.8 probes on Kubernetes), firewall or network-policy support. A tenant-owned target still gets the
full machine stack — image, enrollment, tailnet, egress layers, LUKS volume, secrets edge: the tenant
supplies compute, never weaker isolation. Its cost appears in the cost report with `cost_basis:
tenant_paid` and zero amounts (§9.3). Who may register targets is the caller's decision (Ever Ops: the
provider's admins in the provider portal; Q-NEW-P24).

**`TargetSpec`** (body of `PUT /v1/tenants/{tenant_id}/targets/{target_id}`; platform targets use the
same shape in Ever One's config):

| Field | Meaning |
|---|---|
| `backend` | `k8s` \| `hetzner` \| `proxmox` \| `nodes` \| `<cloud>` |
| `display_name` | free text for the tenant's admins (never a customer name) |
| `credentials` | **write-only**; stored at `credentials_ref`, never returned or logged; shape per backend (below) |
| `config` | backend settings (below) |
| `locations[]`, `residency_codes[]` | declared; checked by `verify()` where the backend reports location |
| `admits` | tenant targets: `{clients: "all" \| [client_id]}` (only the owner tenant) |
| `limits` | `{max_machines, max_running, max_vcpu, max_concurrent_provisioning}` |
| `cost_model` | `{kind: provider_pricing \| rate_card \| tenant_paid, rate_card?: {eur_per_vcpu_hour, eur_per_gb_ram_hour, eur_per_gb_disk_month, eur_per_ipv4_month}}` — read by `price()` (§3.1) |

| Backend | `credentials` | `config` |
|---|---|---|
| `hetzner` | `{token}` — one project read+write API token | `{api_url?, firewall_name, sentinel_ssh_key, enable_ipv4, enable_ipv6, placement, project_server_limit}` (§3.5) |
| `proxmox` | `{api_url, token_id, token_secret, tls_fingerprint}` — a privilege-separated token holding exactly the role of §3.6 on the pool, storage and VNet | `{pool, vmid_range, templates_vmid_range, storage, sdn_zone, vnet, nodes[], excluded_nodes[], max_concurrent_vms}` |
| `k8s` | `{api_server, ca_bundle, service_account_token}` — the token of the provisioner `ServiceAccount` of §3.8; a kubeconfig with any other user, or one whose `SelfSubjectRulesReview` shows rights beyond §3.8 (e.g. cluster-admin), is refused | `{runtime_class (default gvisor), storage_class (the per-volume-encrypted class), kms {driver: ceph-csi-rbd, kms_id, dek_path_prefix}, node_selector, tolerations[], upstream_resolvers[], network: cilium \| networkpolicy, kubevirt: bool}` |
| `<cloud>` (DigitalOcean first) | `{token}` (`Credentials::Token` of `crates/contracts/cloud`); other clouds document theirs in their plugin (§3.9) | the cloud plugin's firewall, region and image settings |
| `nodes` | `{pool_id, attestation_roots[]}` (later, §3.7) | the Nodes pool's admission rules |

**`VerifyReport`** (response of `:verify`; also written by the daily run and, on the hosted agent
cluster, by the nightly AT-23 isolation run, §3.8):

| Field | Meaning |
|---|---|
| `target_id`, `backend`, `verified_at`, `ok` | `ok` = every `required` check passed |
| `checks[]` | `{check, class: reachability \| permission_positive \| permission_negative \| capability \| isolation, required, ok, detail, duration_ms}` |
| `isolation_modes[]` | Kubernetes: `sandbox` and/or `vm`, as found; VM backends: `[vm]` |
| `credential_scope` | `minimal` \| `too_broad` (`too_broad` fails the report) |
| `locations_observed[]`, `residency_ok` | where the backend says it runs, against the declared codes |
| `next_verify_at` | daily for tenant targets; nightly for the hosted agent cluster |

Probe list per backend (all `required` unless marked):

| Backend | Probes |
|---|---|
| `hetzner` | API reachable (`GET /locations`); token can read and write in its project (create and delete a labelled placement group `one.ever.co/role=verify-probe`); firewall `ever-agent-default` present or creatable; declared locations exist and offer the §9.1 server types |
| `proxmox` | API reachable with the pinned TLS fingerprint; positive: pool, storage and VNet usable; negative: reading a VM outside the pool → 403; SDN zone, VNet and security group `ever-agent` present; at registration and weekly, a probe VM on the VNet cannot reach any private, link-local or CGNAT address (AT-10) |
| `k8s` | API reachable, version ≥ 1.33; `RuntimeClass` `gvisor` with handler `runsc` → `sandbox`; KubeVirt healthy with `/dev/kvm` nodes → `vm` (optional); the encrypted storage class exists with `encrypted: "true"` and the configured KMS id; NetworkPolicy enforcement (Cilium CRDs when `network: cilium`); RBAC positive (create a `ever-one-t-verify-*` namespace and the §3.8 objects in it) and negative (reading Secrets in `kube-system` → 403; a namespace not matching `ever-one-t-*` → refused by the admission policy); `credential_scope` from `SelfSubjectRulesReview`; isolation probes from a probe pod: cluster DNS, the API server, a pod in another namespace, node IPs, `169.254.169.254` and another tenant's instance unreachable, the guest kernel is gVisor's, `/srv` is on the encrypted class |
| `<cloud>` | API reachable; token scopes; firewall-by-tag support; declared regions vs residency; price API reachable |
| `nodes` | attestation quote verifies against `attestation_roots`; daemon version; microVM support (later) |

## 2D. Self-hosted Ever One

Ever One is Apache-2.0 and self-hostable (compose for one host, Kubernetes for more), like Ever Ops and
Ever Now; a self-hosted Ever Ops may point at a self-hosted Ever One or at Ever's hosted one
(README §1). For the provisioner:

| Concern | Hosted (Ever) | Self-hosted (operator) |
|---|---|---|
| Targets | platform targets on Ever's accounts + tenant-owned targets | the operator's targets, registered as platform targets of that installation with **the operator's own credentials** (Hetzner token, Proxmox API token, kubeconfig); same plugins, same minimum permissions, same `:verify` |
| Secrets backend | OpenBao through Ever One's `secrets-openbao` plugin; `bao-edge` path allowlist (IA §4.3) | OpenBao, or for small self-hosts Ever One's built-in **`secrets-ever`** backend (values envelope-encrypted in Ever One's own Postgres under the key ring `ONE_SEAL_KEYS`, a file or env value; no extra service). With `secrets-ever`, Ever One serves the **secrets edge** itself: the same five `bao-edge` paths, per-instance certificate login, 1 h tokens, so the runtime does not change (Q-NEW-P26) |
| Instance CA | OpenBao PKI `pki_instances` | OpenBao PKI, or a built-in CA in Ever One (key sealed by the same key ring); same SAN, TTL and renewal (§5.4) |
| Tailnet | Ever One's Tailscale tailnet and OAuth client (A9) | the operator's own Tailscale tailnet with the same policy file (§6.2); Headscale only if it passes the §6.2 ACL tests and SSH recording (Q-NEW-P25) |
| Archive bucket | Hetzner Object Storage (§8.4) | any S3-compatible bucket (Ever One's `storage-s3`), or the local filesystem (`storage-fs`) for single-host installations |
| Images | built by Ever's CI and published, signed (§4.1) | the operator imports the signed published artefacts (Hetzner snapshot from the published image, Proxmox template from the qcow2, KubeVirt containerDisk / OCI image from GHCR) or builds them from `deploy/docker/agent-base/` |
| Observability | the hosted VictoriaMetrics, vmalert, Loki | any Prometheus-compatible scraper on the tailnet and any Loki; optional |
| Cost | `provider_pricing` and rate cards (§2C) | rate cards the operator sets, or none |
| Callers | Ever Ops (hosted), later Ever Apps hosting, Ever Zero | the operator's self-hosted Ever Ops, or any other caller; registration is the same (§2A.1) |

The change process for the installation's own infrastructure (A12), each platform target's admission
list (`admits`) and the ban on agent machines in the clusters that run the installation's own services
are installation policy, not product code; a self-hosted installation follows its operator's rules. The product rule itself — destroy an agent machine only after
a verified workspace export, with an audit row (§7.8) — is enforced by the code on every installation.

---

## 3. The `Provisioner` contract

### 3.1 Crate and trait

The trait lives in `crates/contracts/provisioner/src/lib.rs` in `ever-co/one`. That crate has no provider SDK dependency: the plugins depend on it, not the reverse. It is internal to Ever One: Ever Ops never links it and sees only the Provisioner API (§2A). In this section "provider" means the **machine backend** (Kubernetes, Hetzner, Proxmox, later other clouds and Ever Nodes), not a tenant (an Ever Ops provider); `MachineRef.provider_id` is the backend's server id, VMID or Kubernetes object UID. The provisioner builds one `Arc<dyn Provisioner>` per **target** (§2C) from `(backend, target config, credentials)` through the backend plugin's registration with the plugin host, so two Hetzner targets are two instances of `provisioner-hetzner`.

```rust
use std::time::Duration;
use async_trait::async_trait;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ProviderKind {
    Kubernetes,              // §3.8
    Hetzner,                 // §3.5
    Proxmox,                 // §3.6
    Nodes,                   // Ever Nodes, §3.7; later
    Cloud(String),           // other clouds, §3.9 ("digitalocean", "aws", "gcp"); later
}

/// `<job_id>.<step>`; max 64 chars. Same key + same request = same result.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

#[derive(Clone, Debug)]
pub struct MachineRef { pub provider: ProviderKind, pub provider_id: String, pub machine_id: MachineId }

#[derive(Clone, Debug)]
pub struct CreateMachine {
    pub machine_id: MachineId,
    pub instance_id: InstanceId,
    pub hostname: String,                 // ag-<short10>
    pub size: MachineSize,                // provider-neutral, resolved by the plugin
    pub image: ImageRef,                  // from resolve_image()
    pub placement: Placement,             // region + allowed locations (residency)
    pub isolation: Isolation,             // effective isolation from §2C step 1; default Sandbox
    pub egress: EgressAllowlist,          // provider-edge allowlist (§6.3): Ever One's base sets + egress_profile + the caller's signed sets
    pub user_data: UserData,              // §5; validated, ≤ 32 KiB
    pub labels: Labels,                   // §1
    pub volumes: Vec<VolumeRef>,          // attach at create (already created)
    pub start: bool,                      // default true
}

/// `Sandbox` = a gVisor pod (Kubernetes only). `Vm` = a VM guest. VM backends satisfy both requests
/// with a VM and record `Vm`; Kubernetes creates a gVisor pod for `Sandbox` and a KubeVirt VM for `Vm`
/// (or returns `Unsupported` when the target offers no `vm` mode, §3.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)] pub enum Isolation { #[default] Sandbox, Vm }

#[derive(Clone, Debug)]
pub struct EgressAllowlist { pub version: u64, pub hosts: Vec<String> /* exact names, no wildcards */, pub ports: Vec<u16> /* 443, 80 */, pub signature: Vec<u8> }

#[derive(Clone, Debug)]
pub enum NetworkMode {
    Allowlisted(EgressAllowlist), // normal operation; re-applied by PUT /v1/machines/{id}/egress and when a quarantine is lifted
    Quarantine,                   // :quarantine — tailnet to the recorder and log shipping only (§6.2)
    DenyAll,                      // :revoke — nothing in or out at the provider edge
}

#[derive(Clone, Debug)]
pub struct EnrollmentDelivery { pub instance_id: InstanceId, pub token: SecretString /* write-only, never logged */, pub expires_at: OffsetDateTime }

#[derive(Clone, Debug)]
pub struct PriceQuote { pub eur_per_hour_running: Decimal, pub eur_per_hour_stopped: Decimal, pub eur_per_gb_month_volume: Decimal, pub eur_per_month_ipv4: Decimal, pub basis: CostBasis /* ProviderPricing | RateCard | TenantPaid */, pub price_ref: String, pub valid_at: OffsetDateTime }

#[derive(Clone, Debug)]
pub struct MachineSize { pub class: SizeClass, pub vcpu: u16, pub ram_gb: u16, pub dedicated_cpu: bool, pub root_disk_gb: u32 }
#[derive(Clone, Copy, Debug)] pub enum SizeClass { Small, Standard, Heavy, XHeavy } // §9.1

#[derive(Clone, Debug)]
pub struct Placement { pub target: TargetId, pub region: Region, pub locations: Vec<String>, pub spread_group: Option<String> }

#[derive(Clone, Debug)] pub enum StopMode { Graceful { timeout: Duration }, Force }

#[derive(Clone, Debug)]
pub enum SnapshotKind { Root, Forensic }   // client data is exported by the instance agent, not here

#[derive(Clone, Debug)]
pub struct SnapshotRequest { pub kind: SnapshotKind, pub description: String, pub labels: Labels }

#[derive(Clone, Debug)]
pub enum RestoreRequest {
    /// New machine from a snapshot (root or forensic): image builds and forensics.
    NewMachineFromSnapshot { snapshot: SnapshotRef, create: CreateMachine },
    /// Roll a machine back to a snapshot in place (Proxmox only; Hetzner returns Unsupported).
    InPlace { machine: MachineRef, snapshot: SnapshotRef },
}

#[derive(Clone, Debug)]
pub enum ResizeTarget { Machine { machine: MachineRef, size: MachineSize }, Volume { volume: VolumeRef, size_gb: u32 } }

#[derive(Clone, Debug)]
pub enum DestroyTarget { Machine(MachineRef), Volume(VolumeRef), Snapshot(SnapshotRef) }

#[derive(Clone, Debug)]
pub enum DestroyReason { ProvisionFailed, EvalRunner, UpgradeOldMachine, Hibernate, Offboarding, Wipe, Trial, Incident }

#[derive(Clone, Debug)]
pub struct DestroyRequest {
    pub target: DestroyTarget,
    pub reason: DestroyReason,
    pub approval_ids: Vec<ApprovalId>,   // = the caller's `approval_refs` (§2A.3); two distinct ones for a prod archive destroy
    pub export_ref: Option<ExportId>,    // verified export (§7.6 E3); required for Hibernate, Offboarding, Trial, Incident (§3.2)
}

#[derive(Clone, Debug)]
pub enum VolumeAttach {
    CreateAndAttach { name: String, size_gb: u32, location: String, labels: Labels },
    Attach(VolumeRef),
    Detach(VolumeRef),
    /// Proxmox: reassign a disk to another VM (`move_disk` with target-vmid). Hetzner: detach + attach.
    Move { volume: VolumeRef, to: MachineRef },
}

#[async_trait]
pub trait Provisioner: Send + Sync + 'static {
    fn kind(&self) -> ProviderKind;

    async fn create(&self, req: CreateMachine, idem: IdempotencyKey) -> Result<Machine, ProvisionError>;
    async fn start(&self, m: &MachineRef, idem: IdempotencyKey) -> Result<OpHandle, ProvisionError>;
    async fn stop(&self, m: &MachineRef, mode: StopMode, idem: IdempotencyKey) -> Result<OpHandle, ProvisionError>;
    async fn snapshot(&self, m: &MachineRef, req: SnapshotRequest, idem: IdempotencyKey) -> Result<Snapshot, ProvisionError>;
    async fn restore(&self, req: RestoreRequest, idem: IdempotencyKey) -> Result<Machine, ProvisionError>;
    async fn resize(&self, target: ResizeTarget, idem: IdempotencyKey) -> Result<OpHandle, ProvisionError>;
    async fn destroy(&self, req: DestroyRequest, idem: IdempotencyKey) -> Result<DestroyReceipt, ProvisionError>;
    async fn status(&self, m: &MachineRef) -> Result<MachineStatus, ProvisionError>;
    /// `m` is the machine for Attach/CreateAndAttach; for Detach/Move it is the current holder.
    async fn attach_volume(&self, m: Option<&MachineRef>, op: VolumeAttach, idem: IdempotencyKey) -> Result<VolumeAttachment, ProvisionError>;
    /// Provider-edge network state of one machine: allowlist, quarantine or deny-all (§2A.3 `:quarantine`, `:revoke`, `/egress`).
    async fn isolate_network(&self, m: &MachineRef, mode: NetworkMode, idem: IdempotencyKey) -> Result<OpHandle, ProvisionError>;
    /// Put a fresh enrollment token where the machine's enroll step finds it (`:rejoin`, IA §3.3).
    async fn deliver_enrollment(&self, m: &MachineRef, e: EnrollmentDelivery, idem: IdempotencyKey) -> Result<OpHandle, ProvisionError>;

    // Support calls (read-only or bookkeeping); no idempotency key needed.
    async fn wait(&self, op: &OpHandle, timeout: Duration) -> Result<OpOutcome, ProvisionError>;
    async fn resolve_image(&self, sel: &ImageSelector) -> Result<ImageRef, ProvisionError>;
    async fn find_by_labels(&self, selector: &LabelSelector) -> Result<Vec<ProviderResource>, ProvisionError>;
    async fn capacity(&self, placement: &Placement, size: &MachineSize) -> Result<CapacityReport, ProvisionError>;
    /// Connectivity, permission and isolation probes for one target (§2C `VerifyReport`); writes nothing outside its probe objects.
    async fn verify(&self, target: &TargetSpec) -> Result<VerifyReport, ProvisionError>;
    /// The target's cost model (§2C `cost_model`) for one size; used by placement (§2C steps 4–5) and `cost.accrue_hourly` (§9.3).
    async fn price(&self, size: &MachineSize, placement: &Placement, isolation: Isolation) -> Result<PriceQuote, ProvisionError>;
}
```

How each backend implements the inputs and methods added for Kubernetes and the lifecycle verbs
(the full per-backend call tables are §3.5, §3.6, §3.8, §3.9):

| Trait item | Hetzner (§3.5) | Proxmox (§3.6) | Kubernetes (§3.8) | DigitalOcean / other clouds (§3.9) | Nodes (§3.7, later) |
|---|---|---|---|---|---|
| `CreateMachine.isolation` | always a VM; records `Vm` | always a VM; records `Vm` | `Sandbox` → gVisor `StatefulSet`; `Vm` → KubeVirt `VirtualMachine`, or `Unsupported` without KubeVirt | always a VM; records `Vm` | microVM; records `Vm` |
| `CreateMachine.egress` | ports-only firewall `ever-agent-default` (names enforced in the guest, §6.3) | ports-only security group `ever-agent` | per-instance `CiliumNetworkPolicy` with `toFQDNs` = the allowlist and DNS rules limited to its names (without Cilium: ports-only `NetworkPolicy`, then the target is `vm`-only) | ports-only cloud firewall by tag | the daemon's host firewall, ports only |
| `isolate_network(Allowlisted)` | (re)attach `ever-agent-default` | (re)apply the `ever-agent` group | patch the instance's `CiliumNetworkPolicy` | (re)attach the default firewall | daemon call |
| `isolate_network(Quarantine)` | Tailscale tag swap (§6.2); firewall unchanged | tag swap | tag swap + the policy reduced to the tailnet paths of `tag:quarantine` | tag swap | tag swap |
| `isolate_network(DenyAll)` | attach firewall `ever-agent-denyall` (no rules), detach the default | VM NIC firewall `DROP` in and out | replace the policy with deny-all ingress and egress | deny-all firewall by tag | daemon deny-all |
| `deliver_enrollment` | write `enroll.toml` and start the enroll oneshot over Tailscale SSH as the break-glass identity (the node key survives a reboot; user-data cannot change) | guest agent `file-write` of `enroll.toml` | create or replace the Secret `ag-<short10>-enroll` mounted into the pod or the VM's cloud-init volume; the runtime's `--init` enroll step picks it up (IA §11.7) | as Hetzner | daemon call |
| `verify` | §2C probe list | §2C probe list | §2C probe list + the AT-23 isolation probes | §2C probe list | attestation (later) |
| `price` | `provider_pricing`: `GET /pricing` for the server type, volume and IPv4 in the location | `rate_card` of the target | `rate_card` × requests (stopped: PVC only) | `provider_pricing` from the cloud's price API | the Nodes economy's rate (later) |
| `stop` / `:hibernate` | power off / delete server, keep volume (A5) | shutdown / delete VM, keep disk | replicas 0 or `runStrategy: Halted`; **hibernate = stop** (PVC kept, nothing destroyed) | power off / delete droplet, keep volume | hibernatable only |

Supporting types (same crate):

- `Machine { r#ref, status, ipv4: Option<IpAddr>, ipv6: Option<IpAddr>, location, image, size_name, created_at, labels, volumes }`
- `MachineStatus { state: MachineState, location, size_name, image_id, protection: bool, volumes: Vec<VolumeRef>, provider_raw: String }`
- `enum MachineState { Creating, Starting, Running, Stopping, Off, Rebuilding, Migrating, Deleting, Missing, Unknown }`
- `OpHandle { provider_op_id: String /* hcloud action id | PVE UPID */, node: Option<String>, started_at }`
- `enum OpOutcome { Succeeded, Failed { code: String, message: String } }`
- `DestroyReceipt { target, provider_confirmed_absent: bool, checked_at }`; `provider_confirmed_absent` is true only after a follow-up GET returned 404/absent
- `ImageSelector { family: "ever-agent-base", version: Option<String>, channel: Channel /* Stable | Canary */, arch: "x86", format: ImageFormat /* HetznerSnapshot | ProxmoxTemplate | Qcow2 | ContainerDisk | Oci */ }`
- `CapacityReport { location_ok: Vec<String>, size_available: bool, project_used: u32, project_limit: u32 }`

### 3.2 Method semantics

| Method | Preconditions | Idempotent behaviour (same key) | Default timeout | Notes |
|---|---|---|---|---|
| `create` | image resolved; volumes exist in a location of `placement` | look up resources labelled `one.ever.co/idem=<hash>`; if found, return them in their current state | 120 s API; caller waits for `Running` | sets delete-protection on; uses the first location in `placement.locations` that has capacity |
| `start` | machine exists | already `Running` → `Ok` with a synthetic `OpHandle` | 120 s | |
| `stop` | machine exists | already `Off` → `Ok` | Graceful 90 s, then Force | Graceful = ACPI shutdown; the caller decides the fallback |
| `snapshot` | machine exists; `Root` should be `Off` (consistency), `Forensic` may run | look up the snapshot by idem label | 30 min | Proxmox: `qm snapshot` without RAM state |
| `restore` | snapshot exists | `NewMachine…` behaves like `create`; `InPlace` checks the current snapshot parent | 30 min | Hetzner `InPlace` → `Unsupported` |
| `resize` | `Machine` must be `Off` on Hetzner; `Volume` can only grow | target size already current → `Ok` | 10 min | Hetzner `change_type` with `upgrade_disk=false` (keeps downsizing possible) |
| `destroy` | `reason` set; prod requires `approval_ids` (the caller's `approval_refs` passed on `:destroy`; Ever One records them, Ever Ops owns the approvals themselves) unless `reason ∈ {ProvisionFailed, EvalRunner, UpgradeOldMachine, Hibernate}`, and **two distinct ones** for `Offboarding`, `Trial` and `Incident` (the archive destroys after which the data exists only as the export, inside its retention window), else `Protected` (`second_approval_required`); **export-before-destroy** (A12): for `reason ∈ {Hibernate, Offboarding, Trial, Incident}` `export_ref` must name an export of the instance that is `verified` and newer than its last `running` period, else `Protected`; `ProvisionFailed` and `EvalRunner` (no client workspace yet) and `UpgradeOldMachine` (the volume moved on, after U3's export) need none; `Wipe` acts on what retention left | already absent → `Ok` with `provider_confirmed_absent=true` | 5 min | turns delete-protection off, deletes, re-reads until 404; writes a `machine_destroy_audit` row (§7.8) |
| `status` | — | pure read | 15 s | `Missing` when the provider returns 404 |
| `attach_volume` | same location (Hetzner) / same node or shared storage (Proxmox) | already attached to that machine → `Ok` | 120 s | never formats; formatting (LUKS) is the instance agent's job on VM guests, the CSI driver's on `sandbox` pods (§3.8) |
| `isolate_network` | machine exists | the requested mode already applied (same allowlist `version`) → `Ok` | 60 s | `DenyAll` and `Quarantine` are applied before any other step of a kill switch; an `Allowlisted` older than the applied `version` is refused (`Conflict`) |
| `deliver_enrollment` | machine `running`; the caller minted the token | same token already delivered → `Ok` | 120 s | the token is never logged or stored; the delivery object (file or Secret) is removed after `machine.identity_issued` |
| `verify` | target credentials readable | pure probes (creates only `verify-probe` objects and removes them) | 10 min | see the §2C probe list |
| `price` | — | pure read (cached ≤ 1 h per target and size) | 15 s | `tenant_paid` targets return zero amounts |

### 3.3 Idempotency rules

1. Every mutating call carries an `IdempotencyKey`. The provisioner writes a row to `provider_ops(idem_key PK, job_id, step, provider, request_hash, provider_op_id, resource_id, status, created_at)` **before** it calls the provider and updates the row afterwards.
2. On retry, the plugin checks `provider_ops` first. If `provider_op_id` is set, it **waits** on that operation instead of issuing a new one.
3. If the row exists without `provider_op_id` (a crash between the call and the write), the plugin searches the provider before creating anything: by the `one.ever.co/idem` label (Hetzner) or by the reserved VMID and tag (Proxmox).
4. Same key with a different `request_hash` → `ProvisionError::IdempotencyMismatch`. This is a bug, so it is not retried.
5. Keys are never reused across jobs; `job_id` is a ULID.

### 3.4 Errors

```rust
#[derive(thiserror::Error, Debug)]
pub enum ProvisionError {
    #[error("not found: {0}")] NotFound(String),
    #[error("conflict/locked: {0}")] Conflict(String),               // action in progress, resource locked
    #[error("quota exceeded: {resource}")] QuotaExceeded { resource: String },
    #[error("capacity unavailable in {location} for {size}")] CapacityUnavailable { location: String, size: String },
    #[error("rate limited, retry after {retry_after:?}")] RateLimited { retry_after: Duration },
    #[error("provider unavailable: {0}")] ProviderUnavailable(String), // 5xx, network
    #[error("timeout waiting for {0}")] Timeout(String),
    #[error("image not found: {0}")] ImageNotFound(String),
    #[error("invalid request: {0}")] InvalidRequest(String),
    #[error("unauthorized/forbidden")] Unauthorized,
    #[error("unsupported on this provider: {0}")] Unsupported(String),
    #[error("protected resource: {0}")] Protected(String),          // delete-protection or a policy rule
    #[error("idempotency mismatch for {0}")] IdempotencyMismatch(String),
    #[error("internal: {0}")] Internal(String),
}
impl ProvisionError { pub fn retryable(&self) -> bool { matches!(self,
    Self::Conflict(_) | Self::RateLimited{..} | Self::ProviderUnavailable(_) | Self::Timeout(_)) } }
```

Mapping:

| Hetzner `error.code` | Proxmox | `ProvisionError` |
|---|---|---|
| `not_found` | 404 / "does not exist" | `NotFound` |
| `locked`, `conflict`, `server_not_stopped` | 500 "VM is locked" / task running | `Conflict` |
| `resource_limit_exceeded` | — | `QuotaExceeded` |
| `resource_unavailable`, `placement_error` | no node with free RAM (pre-check) | `CapacityUnavailable` |
| `rate_limit_exceeded` (HTTP 429) | 429 | `RateLimited` (from the `RateLimit-Reset` header) |
| 5xx, `unavailable`, `timeout` | 5xx, connection refused | `ProviderUnavailable` |
| `invalid_input`, `uniqueness_error` | 400 | `InvalidRequest` (on a name clash, look up by idem label first) |
| `unauthorized`, `forbidden` | 401/403 | `Unauthorized` (pages security on-call) |
| `protected` | `protection: 1` | `Protected` |

The Kubernetes mapping (API status codes and conditions) is in §3.8; each other cloud documents its own (§3.9).

**`ProvisionError` and the API's own checks → HTTP** (the only mapping; §2A.1 refers here). Body:
`application/problem+json` with `code`, `retryable`, and `scope` / `reason` where listed.

| Source | HTTP | `code` | `retryable` | Notes |
|---|---|---|---|---|
| caller certificate or tailnet source invalid (§2A.1) | 401 | `unauthorized` | no | |
| caller authenticated but the route or tenant is outside its scopes | 403 | `forbidden` | no | another caller's tenant answers `404 not_found` instead |
| `NotFound` | 404 | `not_found` | no | |
| `Conflict` | 409 | `conflict` | yes | body names the running `pjob_id` (§2A.2) |
| `IdempotencyMismatch` | 409 | `idempotency_mismatch` | no | a caller bug |
| `InvalidRequest` | 422 | `invalid_request` | no | |
| `ImageNotFound` | 422 | `image_not_found` | no | the pinned or channel image is missing for the chosen target's format |
| target policy evaluation (§2C) | 422 | `policy_denied` | no | `reason`: `backend_not_allowed` \| `target_not_allowed` \| `residency` \| `region` \| `cost_ceiling` \| `target_admission` \| `isolation` |
| `Protected` | 423 | `protected` | no | `reason`: `export_not_verified` \| `second_approval_required` \| `legal_hold` \| `delete_protection` \| `machines_on_target` |
| tenant quota (§9.2) | 429 | `quota_exceeded` | no | `scope: tenant` |
| `QuotaExceeded` from the backend, or the target's `limits` (§2C) | 429 | `quota_exceeded` | no | `scope: target` |
| installation-wide limit (Ever One global machine cap) | 429 | `quota_exceeded` | no | `scope: global` |
| `RateLimited`, or the caller's own rate limit (§2A.1) | 429 | `rate_limited` | yes | `Retry-After` |
| `Unauthorized` from the backend (Ever One's credential to the target refused) | 502 | `target_unauthorized` | no | pages security on-call; the target goes `degraded` |
| `Internal` | 500 | `internal` | yes | |
| `Unsupported` | 501 | `unsupported` | no | e.g. `InPlace` restore on Hetzner, `vm` on a cluster without KubeVirt when named explicitly |
| `CapacityUnavailable` (after every location and candidate target, §2C step 5) | 503 | `capacity_unavailable` | yes | `Retry-After: 300` |
| `ProviderUnavailable` | 503 | `provider_unavailable` | yes | |
| `Timeout` | 504 | `timeout` | yes | the backend did not finish within the method's timeout (§3.2) |

`quota_exceeded` has exactly the three scopes `tenant`, `target` and `global`. A job that fails
asynchronously reports the same `code` in `machine.failed {step, code}` (§2A.4).

Retry policy for retryable errors inside one step: exponential backoff 2 s × 2ⁿ, cap 60 s, max 6 attempts, and at least `RateLimited.retry_after`. `CapacityUnavailable` is not retried in the same place: the job tries the next location that the residency allows (§8.6), then the next candidate target of the policy (§2C step 4, same backend unless the request named none), then fails the step.

### 3.5 `provisioner-hetzner`

Serves the platform Hetzner targets (for example `hetzner-eu` / `hetzner-us`) and any tenant-owned or
self-hosted Hetzner project registered as a target (§2C), each with its own token.

Config (`EVER_PROV_HETZNER_*`, per target; the token comes from the target's `credentials_ref`):

| Key | Default | Meaning |
|---|---|---|
| `API_URL` | `https://api.hetzner.cloud/v1` | |
| `TOKEN` | — | project token |
| `FIREWALL_NAME` | `ever-agent-default` | created/verified when the provisioner starts (reconciled, never deleted) |
| `SENTINEL_SSH_KEY` | `ever-agent-nologin` | public key registered so that Hetzner never generates a root password; nobody keeps its private key |
| `ENABLE_IPV6` | `true` | |
| `ENABLE_IPV4` | `true` | required because github.com has no IPv6 (if it gains IPv6, IPv6-only becomes an option) |
| `PLACEMENT` | `spread-per-client` | one `spread` placement group `pg-<tenant short10>-<client short10>` per (tenant, client) pair (max 10 servers per group; the 11th instance goes into `pg-<tenant>-<client>-2`). A batch's members (an Ever Ops team) share their pair's group, so a team of up to 10 is spread across hosts (§7.10). |
| `PROJECT_SERVER_LIMIT` | `50` | how many servers the provisioner may have in the project; not above the limit Hetzner gives it (§9.2) |

Calls:

| Trait method | Hetzner API |
|---|---|
| `resolve_image` | `GET /images?type=snapshot&status=available&label_selector=one.ever.co/role=agent-image,one.ever.co/image-family=ever-agent-base,one.ever.co/image-version=<v>` (or `one.ever.co/channel=stable`, newest `created`). Exactly one result, or `ImageNotFound`. |
| `create` | `POST /servers` with `name`, `server_type` (from the §9.1 size map, validated against `GET /server_types` availability in the location), `image` (snapshot id), `location`, `labels`, `user_data`, `ssh_keys:[SENTINEL]`, `firewalls:[{firewall:<id>}]`, `placement_group`, `public_net{enable_ipv4,enable_ipv6}`, `volumes:[ids]`, `automount:false`, `start_after_create:true`; then `POST /servers/{id}/actions/change_protection {delete:true, rebuild:true}` |
| `start` / `stop` | `POST /servers/{id}/actions/poweron` / `shutdown` (graceful) / `poweroff` (force) |
| `snapshot` | `POST /servers/{id}/actions/create_image {type:"snapshot", description, labels}` |
| `restore` (new machine) | `create` with `image = snapshot id` |
| `resize` (machine) | `POST /servers/{id}/actions/change_type {server_type, upgrade_disk:false}` (server must be off) |
| `resize` (volume) | `POST /volumes/{id}/actions/resize {size}` (grow only) |
| `attach_volume` | create: `POST /volumes` (`format:null`, `automount:false`, same `location`); attach: `POST /volumes/{id}/actions/attach {server, automount:false}`; detach: `…/detach`; then `change_protection {delete:true}` on the volume |
| `destroy` | `change_protection {delete:false}`, then `DELETE /servers/{id}` (primary IPs created with the server have `auto_delete=true`), `DELETE /volumes/{id}` (must be detached) or `DELETE /images/{id}`; then GET until 404 |
| `status` | `GET /servers/{id}` |
| `wait` | poll `GET /actions/{id}` every 2 s until `success`/`error` |
| `find_by_labels` | `GET /servers|volumes|images|placement_groups?label_selector=…` (paginate with `per_page=50`) |
| `capacity` | `GET /server_types`, `GET /datacenters` (`server_types.available`), `GET /pricing`. The API does not expose project limits, so the provisioner counts its own resources against `PROJECT_SERVER_LIMIT` (and against the per-tenant quota, §9.2, and the target's limits, §2C). |

**Firewall `ever-agent-default`.** It is applied with `apply_to: [{type:"label_selector", label_selector:{selector:"one.ever.co/role=agent-instance"}}]`, so every new server gets it before its first boot:

| Direction | Protocol | Port | Destination/source | Why |
|---|---|---|---|---|
| in | — | — | (no rules) | **deny all inbound**; Tailscale works through NAT traversal and DERP |
| out | TCP | 443 | 0.0.0.0/0, ::/0 | HTTPS (allowlisted names, Tailscale control/DERP) |
| out | TCP | 80 | 0.0.0.0/0, ::/0 | apt mirrors (filtered by the proxy on the VM) |
| out | UDP | 41641 | 0.0.0.0/0, ::/0 | WireGuard direct paths |
| out | UDP | 3478 | 0.0.0.0/0, ::/0 | STUN |
| out | UDP+TCP | 53 | Hetzner recursive resolvers only (`185.12.64.1/32`, `185.12.64.2/32`, `2a01:4ff:ff00::add:1/128`, `2a01:4ff:ff00::add:2/128`) | DNS |
| out | UDP | 123 | 0.0.0.0/0, ::/0 | NTP |
| out | ICMP | — | 0.0.0.0/0, ::/0 | PMTU |

Once any outbound rule exists, a Hetzner firewall denies every outbound connection that is not listed. SSH (22), SMTP (25/465/587) and every other port are therefore closed at the provider. Domain-level filtering happens on the VM (§6.3).

**No private networks.** Instances are never attached to a Hetzner private network. The only path between machines is the tailnet, and its ACLs forbid instance-to-instance traffic.

### 3.6 `provisioner-proxmox` (any Proxmox VE cluster as a target)

The plugin drives any Proxmox VE ≥ 9 cluster that the platform, a tenant or a self-hosting operator
registers as a target (§2C), with that cluster's own token, pool, VMID range, storage and SDN zone in the
target config. The values below are the example target `proxmox-1`. Which tenants' machines — trials
or not — go to a Proxmox target is target policy (§2C), not a rule of this plugin.

Config (`EVER_PROV_PVE_*`, per target; the token comes from the target's `credentials_ref`):

| Key | Default | Meaning |
|---|---|---|
| `API_URL` | the cluster API VIP | a single node's address would be a single point of failure |
| `TOKEN_ID` | `ever-one-provisioner@pve!worker` | dedicated token with privilege separation |
| `TLS_FINGERPRINT` | pinned SHA-256 of the PVE certificate | the cluster certificate is self-signed |
| `POOL` | set per target | every agent VM and template lives here |
| `VMID_RANGE` | `7000–7999` for instances, `6900–6999` for templates | must not overlap existing guests |
| `STORAGE` | set per target (`PVE_AGENT_STORAGE`, A11; e.g. `ceph-vm`) | Ceph RBD storage for root and data disks |
| `SDN_ZONE` / `VNET` | `evagent` / `evagnt0` | SDN **simple** zone with SNAT and DHCP, subnet `10.77.0.0/22`, gateway `10.77.0.1` (Q-NEW-P4) |
| `NODES` | every node of the cluster | candidate nodes; the plugin picks the node with the most free RAM and skips nodes listed in `EXCLUDED_NODES` |
| `MAX_CONCURRENT_VMS` | `6` | guard on the cluster's capacity (§9.2) |

**Token privileges** (role `EverAgentProvisioner`): `VM.Allocate, VM.Clone, VM.Config.CPU, VM.Config.Memory, VM.Config.Disk, VM.Config.Network, VM.Config.Options, VM.Config.Cloudinit, VM.PowerMgmt, VM.Snapshot, VM.Snapshot.Rollback, VM.Audit, VM.GuestAgent.FileWrite, VM.GuestAgent.Audit, Datastore.AllocateSpace, Datastore.Audit, SDN.Use`. They are granted **only** on `/pool/<POOL>`, `/storage/<STORAGE>` and `/sdn/zones/evagent/evagnt0`, so the token cannot see or touch any other guest. This matters when other production workloads run on the same cluster. Creating the role, pool, token and SDN zone is a host-level change, made by the cluster's administrators under the installation's change process.

Calls:

| Trait method | Proxmox API (`/api2/json`) |
|---|---|
| `resolve_image` | `GET /pools/<POOL>` → the template VM (`template=1`) tagged `img-<yyyy-mm[-n]>` |
| `create` | reserve a VMID (DB sequence inside `VMID_RANGE`, row in `provider_ops`) → `POST /nodes/{tnode}/qemu/{template}/clone {newid, name, pool, full:1, storage, target:{node}}` → wait for the UPID → `POST /nodes/{node}/qemu/{vmid}/config {cores, memory, net0:"virtio,bridge=evagnt0,firewall=1", ipconfig0:"ip=dhcp", smbios1:"serial=<instance_id>", tags, description, agent:"enabled=1", onboot:0, protection:1}` (the SMBIOS serial is the enrollment binding, IA §3.1) → data disk (`attach_volume`) → `status/start` → wait for the guest agent → `POST /nodes/{node}/qemu/{vmid}/agent/file-write {file:"/etc/ever-instance-agent/enroll.toml", content}`, which is the Proxmox equivalent of user-data (§5.3) |
| `start` / `stop` | `POST …/status/start`, `…/status/shutdown {timeout}`, `…/status/stop` |
| `snapshot` | `POST …/snapshot {snapname:"s-<idem26>", vmstate:0, description}` |
| `restore` | `InPlace`: `POST …/snapshot/{snapname}/rollback`; `NewMachine…`: clone with `snapname` |
| `resize` | machine: `POST …/config {cores, memory}` + reboot; volume: `PUT …/resize {disk:"scsi1", size:"<n>G"}` |
| `attach_volume` | create: `POST …/config {scsi1:"<STORAGE>:<size>,discard=on,ssd=1"}`; move: `POST …/move_disk {disk:"scsi1", "target-vmid", "target-disk":"scsi1"}`; detach: `POST …/config {delete:"scsi1"}` (the disk becomes `unused0`, kept) |
| `destroy` | `config {protection:0}` → `status/stop` → `DELETE /nodes/{node}/qemu/{vmid}?purge=1&destroy-unreferenced-disks=1`; snapshot: `DELETE …/snapshot/{name}` |
| `status` | `GET /cluster/resources?type=vm` filtered by VMID, then `GET …/status/current` |
| `wait` | `GET /nodes/{node}/tasks/{upid}/status` every 2 s |

**Proxmox firewall** on every agent VM NIC. The cluster-level security group `ever-agent` (created once) contains:

- `OUT DROP` to `192.168.0.0/16`, `10.0.0.0/8` (except `10.77.0.1` for DHCP and DNS), `172.16.0.0/12`, `169.254.0.0/16` and `100.64.0.0/10`;
- `IN DROP` for everything;
- `OUT ACCEPT` to the internet on the same ports as the Hetzner firewall.

The VM reaches the internet through the node's SNAT and reaches **nothing on the cluster's LAN** (acceptance test AT-10). Tailscale traffic is encapsulated UDP to public addresses, so these rules do not affect it.

### 3.7 Future backend: `provisioner-nodes` (Ever Nodes)

**Ever Nodes** are user-contributed compute that attaches to Ever One and can
host apps, agents and inference. For agent machines a Node is a **third implementation of the same
`Provisioner` trait** (`ProviderKind::Nodes`, crate `crates/plugins/provisioner-nodes`). Nothing in the
Provisioner API or in the callers changes when it arrives (README §3): a Nodes pool is one more target
(§2C), and a caller can at most pass `backend: "nodes"` or leave `backend: "auto"` for the target policy
to decide.

**Shape.** A Node runs an Ever One node daemon (`ever-node`) that registers outbound over the
tailnet (no inbound, same as an agent VM) and exposes a small VM API (KVM/Firecracker microVMs or
nested Proxmox). The plugin maps the trait onto it: `create` = boot a microVM from the
`ever-agent-base` image (distributed as a signed disk image, verified on the Node), `attach_volume` =
a LUKS volume on the Node's disk (key still from `kv-instances/<id>/volume`, so the Node operator never
holds it), `destroy` = delete + secure-erase of the volume file, `capacity` = the Node's advertised and
measured free resources, `find_by_labels` = the daemon's inventory.

**What it needs before any agent machine may run on a Node:**

| Requirement | Why | How (direction, not built) |
|---|---|---|
| **Attestation** | prove the Node runs the unmodified daemon, hypervisor and image | TPM 2.0 measured boot + remote attestation (or AMD SEV-SNP / Intel TDX reports where available) checked by the provisioner at registration and at every `create`; the image digest is part of the quote |
| **Isolation guarantees** | the Node owner must not read customer data or the agent's memory | hardware-backed confidential VMs (SEV-SNP/TDX) for anything above "trial"; at minimum a microVM per instance, LUKS with a key that never touches the Node's host OS (released only to an attested guest), no shared filesystems, no host-side snapshots |
| **Network** | same egress and no-inbound rules as §6 | the guest runs the same nftables/unbound/egress stack; the daemon applies a provider-firewall equivalent on the host; the Node is a separate tailnet tag `tag:ever-node` with no ACL path to any instance |
| **Availability and exit** | a Node can disappear | instances on Nodes are treated as hibernatable-only: no SLA, data exported nightly (§7.6) so a lost Node loses ≤ 1 day; `fleet.reconcile` marks a silent Node's machines `unhealthy` after 5 min and `failed` after 30 min |
| **Cost and payment** | Node owners earn $EVER under the Nodes economy | the cost tags of §9.3 carry `backend=nodes` and the Node id; payout is the Nodes economy's concern, not Ever Ops' |
| **Audit** | prove where a customer's work ran | every machine records the Node id and attestation quote; the customer-facing audit (Ever Ops) shows "community compute" vs "Ever One cloud" |

**Which workloads may run there** (default until an audit of the Nodes stack passes, Q-NEW-P17):
only `mode=trial` instances and instances whose engagement is flagged **non-sensitive** by Ever Ops (a
customer opt-in on the engagement: public repos or demo data only), never `residency` other than
`eu`/`us-*` matched to the Node's attested location, never `eu-strict`, never `homelab`, and never an
instance of a tenant that has not opted in. Before that audit the API refuses any target policy that
lists `nodes`, so `backend: "auto"` can never select Nodes; a `backend: "nodes"` request for a
disallowed instance gets `422 policy_denied`.

### 3.8 `provisioner-k8s` (Kubernetes targets)

A Kubernetes target is any conformant cluster (≥ 1.33): a hosted installation's dedicated agent
cluster, a tenant's own cluster or a self-hosting operator's. One machine = one isolated guest per instance; plain `runc` pods
are **never** used for agent instances. Isolation is **per-tenant policy** (§2C `k8s_isolation`). The plugin reuses the Kubernetes API client of Ever One's
`crates/plugins/runner-k8s` (HTTP through `ever-one-outbound`, service-account token auth).

**The hosted agent cluster.** On a hosted installation the Kubernetes backend runs **only** on a
dedicated agent cluster. The clusters that run the installation's own services are forbidden for agent
workloads; a cluster with only the `runc` handler and an unencrypted storage class fails `verify()`.
Building the agent cluster is an infrastructure change of the installation (it touches the hypervisor,
Ceph and OpenBao):

| Item | Dedicated agent cluster |
|---|---|
| Nodes | VMs reserved for the cluster (3 control-plane + ≥ 3 workers, spread over the hypervisor's hosts), no shared workloads, no CI runners |
| Container runtime | containerd with the gVisor `runsc` handler; `RuntimeClass` `gvisor` (handler `runsc`) on every worker — the only class agent pods may use (an admission policy rejects agent pods without it) |
| Network | Cilium (NetworkPolicy + `CiliumNetworkPolicy` with `toFQDNs` and DNS rules, Hubble flow logs) |
| Storage | **ceph-csi RBD** (`rbd.csi.ceph.com`) against a dedicated Ceph pool with its own cephx user; an encrypted StorageClass with `encrypted: "true"`, `encryptionType: block` (LUKS2 opened by the CSI node plugin) and an `encryptionKMSID` that names ceph-csi's **Vault KMS** (type `vault`) pointed at the installation's OpenBao, Kubernetes auth for the CSI service accounts only, mount `kv-csi`; ceph-csi generates **one data-encryption key per PVC** and stores it at `kv-csi/data/<cluster>/<rbd image id>`, readable only by the CSI driver's role |
| Crypto-shred | deleting that one KV entry (`kv metadata delete`, all versions) makes the PVC's RBD image unreadable for good; the wipe (§7.8 W3) deletes it, re-reads it until 404 and checks the RBD image is gone (§8.5) |
| KubeVirt | optional: without it the cluster offers `sandbox` only, and `vm` requests go to Hetzner or Proxmox through target policy (§2C step 2); a nested-virtualisation node pool adds `vm` |
| Isolation probes | AT-23 runs **nightly** on the cluster's stage namespaces and writes a `VerifyReport` (§2C); a failure marks the target `degraded` |

**CI.** The plugin's per-PR tests run against **kind** (API-level: objects, labels, RBAC, admission,
idempotency, error mapping) with the `runc` handler and a stub storage class; nothing in CI claims
isolation. The gVisor, Cilium and encryption assertions run only nightly on the agent cluster (AT-23).

**Isolation modes:**

| Mode | Used when | Guest | Parity with a VM backend |
|---|---|---|---|
| `sandbox` (**the default**) | every placement on Kubernetes unless the effective isolation is `vm`; the target must offer a gVisor `RuntimeClass` (name from the target config, default `gvisor`, handler `runsc`), checked by `:verify` | **one pod per instance** with `runtimeClassName: gvisor`, under the gVisor user-space kernel, running the OCI form of the base image, in the tenant's namespace | every control is kept through the substitutions below; all workloads may run here except releases whose runtime needs rootless Docker (OpenClaw, OpenHands), which Ever Ops sends with `machine.isolation: "vm"` |
| `vm` (only on request) | the effective isolation is `vm` — the tenant's or client's policy says `k8s_isolation: vm`, or the request says `machine.isolation: "vm"` — **and** the target has KubeVirt ≥ 1.4 installed and healthy, with nodes exposing `/dev/kvm` | a KubeVirt `VirtualMachine` per instance booting the base image as a containerDisk | full: the same stack as Hetzner/Proxmox (systemd, nftables/unbound egress, LUKS `/srv`, tailscaled with TUN, auditd, rootless Docker) |

`:verify` records the modes a target offers (`isolation_modes`, §2C); a cluster without a gVisor
`RuntimeClass` is refused as a target (`unsupported`). A request whose effective isolation is `vm` never
lands on a cluster without KubeVirt: target policy then picks a KubeVirt target, or a Hetzner or Proxmox
target the policy allows (VMs by construction), or answers `422 policy_denied {reason: isolation}`
(§2C step 2). Kata Containers is not a supported mode.

**gVisor substitutions in `sandbox` mode** (each control is replaced, never dropped): in-guest nftables
→ a per-instance `CiliumNetworkPolicy` with `toFQDNs` built from the same signed allowlist (or, without
Cilium, a `NetworkPolicy` that allows only the in-pod egress proxy's upstream resolution path) plus the
`ever-egress` CONNECT proxy, which runs in user space; LUKS → a PVC from a storage class with
per-volume encryption by the CSI driver (on the hosted agent cluster: ceph-csi with its Vault KMS and one
key per PVC, above; crypto-shred = delete that key), so the pod runs no `cryptsetup` and needs no
`volume` lease item, and the target is refused if no such class exists; TUN → `tailscaled
--tun=userspace-networking` (Tailscale SSH still works); systemd → the supervisor's `--init` mode, which
supervises the harness processes itself; rootless Docker → unavailable, so OpenClaw and OpenHands
(which need it for their sandboxes) run only in `vm` mode or on a VM backend. The pod runs under Pod
Security `restricted` with one uid; IA §11.7 is the sandbox profile and lists every control it drops.

**Per tenant** (created when the tenant first uses the target; reconciled; never deleted while machines
exist):

- Namespace `ever-one-t-<tenant short10>-<env>` labelled `one.ever.co/managed-by=ever-one-provisioner`
  and `one.ever.co/tenant=<id>`; Pod Security Admission `restricted` for the `sandbox` pods (KubeVirt
  launcher pods of `vm` mode follow KubeVirt's own admission profile);
  `automountServiceAccountToken: false` on every service account.
- `ResourceQuota` and `LimitRange` from the tenant's quota (§9.2) and the target's limits.
- **Default-deny NetworkPolicy** for ingress and egress, plus one egress policy for agent guests: UDP
  41641 and 3478, TCP 443 and 80 to `0.0.0.0/0` and `::/0` **except** the pod CIDR, the service CIDR,
  the node addresses, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10` and
  `169.254.0.0/16`; DNS (UDP/TCP 53) only to the target's configured upstream resolvers (the in-guest
  unbound's upstreams, §6.4). With Cilium the same rules as a `CiliumNetworkPolicy` with `toEntities:
  [world]` and an explicit deny of `cluster`, `host` and `kube-apiserver`. No `Service`, `Ingress` or
  `hostNetwork` for agent guests: the tailnet is the only path in, as on Hetzner (§3.5, §6.5).
- No instance can reach another instance (ingress deny plus the tailnet ACL, §6.2).

**Per instance** (names as §1):

| Object | `sandbox` (gVisor pod, default) | `vm` (KubeVirt) |
|---|---|---|
| Compute | `StatefulSet ag-<short10>` with 1 replica (one pod per instance; on a lost node `fleet.reconcile` applies the out-of-service taint and force-deletes the pod so it reschedules with its PVC, §7.9), `runtimeClassName: gvisor` (the target's gVisor class), requests = limits from §9.1, `hostname: ag-<short10>`, the IA §11.7 security context | `VirtualMachine ag-<short10>` (`runStrategy: Always`/`Halted`), CPU and memory from §9.1, `firmware.serial = <instance_id>` (the enrollment binding, like the Proxmox SMBIOS serial) |
| Root disk | the OCI image `ghcr.io/ever-co/agent-base:<version>` (the same base image's root filesystem), pulled by digest | a DataVolume from the containerDisk `ghcr.io/ever-co/agent-base-vm:<version>` (the same base image, §4.1) |
| Data volume (`/srv`) | **one PVC per instance**, `agv-<short10>`, `volumeMode: Filesystem`, from the per-volume-encrypted class (above; its own DEK); exported before it is ever deleted (§3.2, §7.8) | PVC `agv-<short10>`, `volumeMode: Block`, LUKS inside the guest (§8.1); exported before it is ever deleted |
| user-data | the `enroll.toml` from the Secret `ag-<short10>-enroll` mounted read-only at `/etc/ever-instance-agent/enroll.toml` (`defaultMode: 0400`), the trust anchors from `ag-<short10>-trust`; the enroll Secret is deleted after `machine.identity_issued` and re-created by `deliver_enrollment` for `:rejoin` | `cloudInitNoCloud` from a Secret `ag-<short10>-userdata` holding the §5.1 document; the Secret is deleted after `machine.identity_issued` |
| Labels | every §1 label (incl. `one.ever.co/isolation`) on the StatefulSet or VM, the PVC, the Secret and the pod template | same |

Enrollment binding: `provider_server_id` is the StatefulSet pod's or VirtualMachine's UID (and, on
KubeVirt, the firmware serial); there is no source-IP check because traffic leaves through node SNAT,
as on Proxmox (§5.3). The metadata address `169.254.169.254` is blocked by the NetworkPolicy and in the
guest (§6.3).

| Trait method | Kubernetes API |
|---|---|
| `resolve_image` | the target's image map: version → containerDisk or OCI digest (published by the image pipeline, §4.1), checked with `cosign verify` against the image workflow's identity before first use on a target |
| `create` | ensure the tenant namespace objects; create the PVC (`attach_volume`) and the user-data Secret, then the `StatefulSet` (`sandbox`) or `VirtualMachine` (`vm`); idempotency by the `one.ever.co/idem` label (§3.3) |
| `start` / `stop` | StatefulSet `replicas` 1 / 0 (`terminationGracePeriodSeconds: 90`); KubeVirt `runStrategy` `Always` / `Halted` (ACPI shutdown, then force after the timeout). **`:hibernate` = `stop`**: nothing is destroyed, the PVC stays bound, the sub-state is recorded as `hibernated` and only the PVC accrues cost; resume = `start` plus the fresh enrollment token of `:resume` delivered through `deliver_enrollment` (a new pod has no identity) |
| `snapshot` | `Root`/`Forensic`: a CSI `VolumeSnapshot` of the root DataVolume (`vm`) if the storage class supports snapshots, else `Unsupported`; the data PVC stays ciphertext either way |
| `restore` | `NewMachineFromSnapshot`: a DataVolume cloned from the `VolumeSnapshot`; `InPlace` → `Unsupported` |
| `resize` | machine: patch CPU and memory (applied at the next start); volume: PVC expansion where the class has `allowVolumeExpansion`, else `Unsupported` |
| `destroy` | delete the StatefulSet or VM and the Secrets; the PVC only under the export-before-destroy rule (§3.2: a verified export of the instance exists); re-read until `NotFound`; the PVC's DEK is crypto-shredded by the wipe (§7.8 W3) |
| `isolate_network` | patch or replace the instance's `CiliumNetworkPolicy` (`Allowlisted` / `Quarantine` / `DenyAll`, §3.1) |
| `deliver_enrollment` | create or replace the Secret `ag-<short10>-enroll` (the pod sees the projected update within the kubelet sync period; VMs: the cloud-init Secret, then a guest-agent nudge) |
| `verify` | the §2C probe list, the RBAC probes below and the isolation probes (below; nightly on the hosted cluster) |
| `price` | the target's `rate_card` × requests per running hour; PVC GB-months while the PVC exists |
| `status` | VM/VMI phase or pod phase → `MachineState` (`NotFound` → `Missing`) |
| `attach_volume` | create the PVC; attach = reference it in the VM or pod spec (takes effect at start); `Move` = rebind the PVC to the new VM or StatefulSet in the same namespace |
| `wait` | watch the object until the expected phase or the timeout |
| `find_by_labels` | label selectors across the target's `ever-one-t-*` namespaces |
| `capacity` | allocatable minus requests on eligible nodes (the target's node selector and tolerations), the tenant's `ResourceQuota`, the target's limits |

Errors: `404` → `NotFound`; `409` → `Conflict`; `403` → `Unauthorized`; `422` → `InvalidRequest`; a
quota rejection (`exceeded quota`) → `QuotaExceeded`; `Unschedulable`/`Insufficient cpu|memory` events
→ `CapacityUnavailable`; `429` → `RateLimited`; `5xx` and connection errors → `ProviderUnavailable`.

**Provisioner RBAC on the target cluster:** a `ServiceAccount` with a `ClusterRole` that may only create,
label and read namespaces named `ever-one-t-*` (enforced by a `ValidatingAdmissionPolicy` that rejects
any other name) and read nodes (capacity), plus a `Role` bound in each such namespace for
VirtualMachines, DataVolumes, PVCs, Secrets, StatefulSets, pods (read, and `delete` with grace 0 for
the lost-node path), NetworkPolicies (and CiliumNetworkPolicies), ResourceQuotas, LimitRanges and
VolumeSnapshots; plus `patch` on nodes, which a second `ValidatingAdmissionPolicy` limits to adding and
removing the taint `node.kubernetes.io/out-of-service` (§7.9). Nothing else. `verify()` checks it
positively and negatively (it must be refused reading Secrets in `kube-system`).

**Cost:** the target's `rate_card` (§2C) × requests per running hour, plus PVC GB-months while the PVC
exists; reported with `cost_basis: rate_card` (§9.3).

**Which cluster on the hosted installation:** the dedicated agent cluster only (above) — never a
cluster that runs the installation's own services, and never a cluster shared with CI runners (Q-NEW-P22).

**Probes** (`verify()`; nightly on the hosted agent cluster as AT-23): from a test instance, the cluster
DNS, the API server, a pod in another namespace, a node IP, `169.254.169.254` and another tenant's
instance are unreachable; the tailnet and the allowlisted internet work, a name outside the allowlist does
not resolve; a `sandbox` pod runs under the target's gVisor `RuntimeClass` (the guest reports the gVisor
kernel, not the node's) and a `vm` guest's kernel differs from the node's; `/srv` is on the encrypted
class (`sandbox`) or a `crypt` device (`vm`); the pod was admitted under Pod Security `restricted` with
no root process (IA §11.7).

### 3.9 Other clouds (`provisioner-<cloud>`, future plugins)

DigitalOcean, AWS, GCP and any other cloud arrive as further implementations of the same `Provisioner`
trait (`ProviderKind::Cloud("digitalocean")`, …), registered like the others and selected only through
target policy (§2C); nothing in the Provisioner API or in callers changes. DigitalOcean is the natural
first one because Ever One already has its client (`crates/plugins/cloud-digitalocean` behind
`crates/contracts/cloud`), which the plugin reuses. A cloud qualifies when its API offers:

| Requirement | Hetzner (§3.5) | DigitalOcean | AWS | GCP |
|---|---|---|---|---|
| deny-all-inbound firewall applied before first boot | Firewall by label selector | Cloud Firewall by tag | security group at launch | VPC firewall rule by network tag |
| block volume, attach/detach, no auto-format | Volumes | Volumes | EBS | Persistent Disk |
| user-data / cloud-init | `user_data` | `user_data` | `UserData` | `user-data` metadata |
| labels or tags on every resource | labels | tags | tags | labels |
| metadata endpoint blockable inside the guest | nftables (§6.3) | same | IMDSv2 with hop limit 1, plus nftables | same |
| hourly price source | `/pricing` | sizes API | Price List API | Cloud Billing Catalog API |
| residency per location | §8.6 | region list | region list | region list |

Each cloud plugin documents its firewall, its §8.6 residency codes and its error mapping (§3.4) before it
may be enabled on any target, and passes AT-01–AT-05, AT-11 and AT-13 on that cloud. **Ever Nodes**
arrive later through the same seam (§3.7).

---

## 4. Base image `ever-agent-base-YYYY.MM[.N]`

### 4.1 Source layout (`ever-co/one` → `deploy/docker/agent-base/`)

```
deploy/docker/agent-base/
  versions.lock.toml        # every pinned version + sha256 (bumped by PR only)
  hetzner.pkr.hcl           # source "hcloud" (packer-plugin-hcloud), location fsn1, server_type cpx31, snapshot labels
  proxmox.pkr.hcl           # source "proxmox-clone" from an Ubuntu cloud-image template in the target's pool
  qemu.pkr.hcl              # source "qemu" → signed qcow2; also wrapped as the KubeVirt containerDisk (`vm` mode)
  oci.pkr.hcl               # source "docker" → OCI image for gVisor sandbox pods (`sandbox` mode, §3.8)
  scripts/
    00-base.sh  10-packages.sh  20-docker-rootless.sh  30-node.sh  40-rust.sh
    50-runtimes.sh  60-ever-binaries.sh  70-observability.sh  80-hardening.sh  90-cleanup.sh
    seal-mount-points.sh    # run by 90-cleanup.sh: the data volume's mount points, empty and immutable
  files/                    # nftables, unbound, auditd rules, systemd units, sysctl, apparmor profiles, vector.toml
  tests/goss.yaml           # image tests (§4.5), run inside Packer and again on first boot
  README.md
```

CI: `.github/workflows/agent-image.yml`. It runs on manual dispatch, on a monthly cron (1st of the month, 03:00 UTC), and on changes to `deploy/docker/agent-base/**`. **One build, every target format**, all from the same scripts and the same `versions.lock.toml`, all labelled or tagged `one.ever.co/channel=canary`:

| Format | For | How |
|---|---|---|
| Hetzner snapshot (one per platform project) | Hetzner targets (§3.5) | `hetzner.pkr.hcl` |
| Proxmox template | Proxmox targets (§3.6) | `proxmox.pkr.hcl` |
| qcow2 (signed, published) | self-hosted and tenant-owned Proxmox or other KVM targets, other clouds' image import (§2D, §3.9) | `qemu.pkr.hcl` |
| OCI image `ghcr.io/ever-co/agent-base:<version>` | Kubernetes targets, `sandbox` mode — the default gVisor pods (§3.8) | `oci.pkr.hcl` (Packer docker builder running the same scripts; kernel and bootloader steps skipped) |
| KubeVirt containerDisk `ghcr.io/ever-co/agent-base-vm:<version>` | Kubernetes targets, `vm` mode (§3.8) | the qcow2 wrapped in an OCI image |

Every artefact is signed with cosign (keyless, the workflow's GitHub OIDC identity); `resolve_image` refuses an unsigned or mismatched one. The Hetzner build server is labelled `one.ever.co/role=image-build` and is destroyed by Packer when the build ends.

### 4.2 `versions.lock.toml` (shape)

```toml
image_family = "ever-agent-base"
ubuntu = "26.04"

[toolchains]
node = "26.<x>.<y>"            # latest Node 26.x at build; checksum from nodejs.org SHASUMS256
rust = "<stable 1.x.y>"        # rustup toolchain, minimal profile + clippy, rustfmt
python = "system"              # Ubuntu's python3 + pipx

[tools]
gh = "<x.y.z>"                 # GitHub CLI .deb, sha256
kubectl = "<1.36.x>"           # matches the target clusters' minor
docker = "<ce x.y>"            # docker-ce + docker-ce-rootless-extras + buildx + compose plugin
playwright_deps = "<playwright x.y>"   # `npx playwright@x.y install-deps` only; browsers fetched per repo

[runtimes]                     # every runtime ships and is enabled from day one; a release selects one per agent (agent.toml [runtime])
claude_code      = { npm = "@anthropic-ai/claude-code",       version = "<pin>", integrity = "sha512-..." }
claude_agent_sdk = { npm = "@anthropic-ai/claude-agent-sdk",  version = "<pin>", integrity = "sha512-..." }   # the `ever-cc-bridge` sdk driver (IA §6.4)
codex            = { npm = "@openai/codex",                   version = "<pin>", integrity = "sha512-..." }
openclaw         = { npm = "openclaw",                        version = "<pin, >= 2026.10.6>", integrity = "sha512-..." }   # under IA §6.7's constraints
openhands        = { image = "<registry>/openhands",          digest = "sha256:<pin>" }
# ever_zero      = { … }                                       # reserved: the Ever Zero agent runtime, added when it ships (IA §6.10)

[ever]
instance_agent  = { version = "<semver>", url = "https://github.com/ever-co/one/releases/...", sha256 = "...", cosign_identity = "..." }
ever_works_node = { npm = "ever-works-node", version = "<pin, >= 0.2.5>", integrity = "sha512-..." }

[observability]
tailscale = "<x.y.z>"          # pkgs.tailscale.com stable apt repo, pinned
vector = "<x.y.z>"
node_exporter = "<x.y.z>"
```

Rule: a runtime version is adopted only after it has been public for **≥ 7 days**. A version that fixes a security issue is adopted at once, through a `.N` rebuild (Q-NEW-P10). Runtimes install into `/opt/ever/`, owned by root with mode 0755, so the agent user cannot modify them.

### 4.3 Build steps

| Script | Does |
|---|---|
| `00-base.sh` | hostname placeholder, locale `C.UTF-8`, timezone UTC, `chrony`, apt sources pinned to the Hetzner/Ubuntu mirrors, `apt-get dist-upgrade` |
| `10-packages.sh` | `build-essential pkg-config libssl-dev git git-lfs curl jq unzip zip zstd age cryptsetup nftables unbound auditd apparmor-utils ufw tmux ripgrep fd-find sqlite3 postgresql-client python3-pip pipx qemu-guest-agent uidmap dbus-user-session fuse-overlayfs slirp4netns`, plus `gh` and `kubectl` as pinned .debs with sha256 checks |
| `20-docker-rootless.sh` | install docker-ce; **disable the system `docker.service`/`docker.socket`**; no `docker` group; set up rootless Docker for user `agent` (`dockerd-rootless-setuptool.sh install`, lingering on) with an AppArmor profile for `rootlesskit`, because Ubuntu restricts unprivileged user namespaces by default |
| `30-node.sh` | Node 26 tarball into `/opt/ever/node`; `corepack enable` (pnpm, yarn); npm global prefix `/opt/ever/npm-global` (root-owned); user-level prefix for `agent` under `/home/agent/.npm-global` |
| `40-rust.sh` | rustup into `/opt/ever/rust` (`RUSTUP_HOME` and the toolchain read-only; per-user `CARGO_HOME=/home/agent/.cargo`) |
| `50-runtimes.sh` | install each pinned runtime (and the Agent SDK bridge) globally with `npm install -g <pkg>@<ver>`, then compare the installed package integrity with the lock file and fail on any mismatch; `docker pull` OpenHands by digest into `agent`'s rootless store; write `/etc/ever-instance-agent/runtimes.json` with **every** runtime marked enabled |
| `60-ever-binaries.sh` | download `ever-instance-agent` into `/opt/ever-instance-agent/releases/<ver>/` (layout IA §11.4), verify its sha256 and run `cosign verify-blob` against the GitHub OIDC identity of the release workflow; install the pinned `ever-works-node`; install the systemd units of IA §2.4 (the supervisor, `ever-agent-enroll.service`, `ever-srv-unlock.service`, `ever-harness@.service`, the CONNECT proxy `ever-egress.service`, the rollback oneshot) plus `ever-nft.service` (the root oneshot nftables loader; named apart from the proxy unit) and the base allowlist `/etc/ever-instance-agent/egress-base.txt` (§6.3); bake in the trust anchors `/etc/ever-instance-agent/trust/` (Instance CA chain — Ever One; release-signing Ed25519 public key and the enrollment-response / egress-policy signing key — both Ever Ops', delivered to the image pipeline as public keys only) and `/etc/ever-instance-agent/image-version` |
| `70-observability.sh` | Tailscale (pinned; `tailscaled` enabled but not logged in), Vector, node-exporter bound to `127.0.0.1:9100` |
| `80-hardening.sh` | §4.6 |
| `90-cleanup.sh` | `cloud-init clean --logs --machine-id`, truncate logs, remove apt caches, remove `/etc/ssh/ssh_host_*`; run `seal-mount-points.sh` (the data volume's mount points, empty and immutable on the root disk, IT-18; not in the sandbox image), then the image tests; `fstrim` |

### 4.4 Users, services, filesystem (what the image must contain)

The image creates the users, units and directories that IA §2.4, §11.3 and §11.4 define. Summary, for the image build:

| User | Purpose (IA §11.3) | Image responsibility |
|---|---|---|
| `root` | only the oneshot units: `ever-agent-enroll.service` (first enrollment), `ever-srv-unlock.service` (LUKS open of `/srv`, §8.1), `ever-nft.service`, `ever-instance-agent-rollback.service` | password locked, no login; the only uid that may reach the metadata address (the enroll step reads the server id) |
| `ever-agent` (990) | the **supervisor** `ever-instance-agent run`: unprivileged, empty capability set, `NoNewPrivileges` (IA §2.1, §2.4, §11.3) | no login, no sudo; polkit rule limited to `ever-harness@*.service`; member of `agentsock` |
| `ever-egress` (991) | the CONNECT proxy `ever-instance-agent egress` (IA §11.2) | no login |
| `agent` | every runtime process, MCP servers, git, tests | no sudo, never in `docker`; rootless Docker set up for it; member of `agentsock` |
| `eval` | eval assertion runner | created, no login |
| `ever-install` | release-time package installs | write access only to `/opt/ever-mcp` and the mise data dir |
| `operator` | Tailscale SSH landing user for operators (operated instances only; an automated instance has no assigned operator, and only `group:sec-admins` and the session broker reach it) | the sudo rule from IA §11.3 only |
| `ever-ops` | **break-glass** landing user for `group:sec-admins` (this spec, §6.2) | full sudo; every session recorded (`enforceRecorder`) and logged by auditd |

Units the image installs and enables: `ever-agent-enroll.service` (root oneshot, runs only while `enroll.toml` exists), `ever-srv-unlock.service` (root oneshot), `ever-instance-agent.service` (+ `-rollback.service`), `ever-egress.service` (the CONNECT proxy, IA §2.4), `ever-nft.service` (root oneshot nftables loader), `unbound.service` (§6.4), `tailscaled.service`, `vector.service`, `prometheus-node-exporter.service`, `auditd.service`, `chrony.service`, `ever-works-node.service` (Fleet node, Phase 2 sessions, IA §12), and `srv.mount`. `srv.mount` is the LUKS-backed `/srv` (§8.1); it is opened by `ever-srv-unlock.service` before the supervisor starts (the supervisor `Requires=srv.mount`), so it is not in `/etc/crypttab`. The supervisor itself is never root.

Runtime environment: IA §11.5 builds every child environment from scratch. The image only has to make the runtimes' switches available, listed in `/etc/ever-instance-agent/runtimes.json`: `DISABLE_AUTOUPDATER=1`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, the Codex and OpenClaw equivalents, and `PLAYWRIGHT_BROWSERS_PATH=/home/agent/.cache/ms-playwright`. Model traffic goes to the relay on `127.0.0.1:7781` with the constant key `ever-local` (IA §4.4).

### 4.5 Image tests (`tests/goss.yaml` + `ever-instance-agent doctor`)

The tests run as the last Packer provisioner **and** on first boot, where the results go into the enrollment request. Any failure fails the build or the provisioning.

| # | Assertion |
|---|---|
| IT-01 | `/etc/ever-instance-agent/image-version` equals the Packer variable |
| IT-02 | `node --version` starts with `v26.`; `rustc`, `cargo`, `gh`, `git`, `kubectl` and `docker` (rootless, as `agent`) all match `versions.lock.toml` |
| IT-03 | `claude --version`, `codex --version` and `openclaw --version` match the lock file; the Agent SDK bridge package matches; the OpenHands image digest is present; `runtimes.json` lists all four runtimes as enabled |
| IT-04 | `ever-instance-agent --version` matches; the build log carries the `cosign verify-blob` pass marker |
| IT-05 | `openssh-server` is not installed (IA §11.1); nothing listens on a non-loopback TCP/UDP port except `tailscaled`'s WireGuard UDP |
| IT-06 | `ufw status` is active with default deny incoming; the nftables table `inet ever_egress` is loaded by `ever-nft.service`; `ever-egress.service` (the CONNECT proxy) runs as `ever-egress` |
| IT-07 | as `agent`: `getent hosts example.com` returns nothing (unbound NXDOMAIN) and `curl -m 5 https://1.1.1.1` fails (nftables drop); `curl -m 5 https://registry.npmjs.org/` **succeeds** |
| IT-08 | as `agent` and as `ever-agent`: `curl -m 3 http://169.254.169.254/` fails (metadata blocked for every uid except root, which only the enroll oneshot uses, IA §11.2) |
| IT-09 | users from §4.4 exist; `agent` and `ever-agent` are not in the `sudo`, `docker`, `adm` or `lxd` groups; `sudo -n true` fails as `agent` and as `ever-agent`; `systemctl show ever-instance-agent -p User` is `ever-agent`; `operator`'s sudoers file matches IA §11.3 byte for byte |
| IT-10 | `agent` cannot write to `/opt/ever`, `/opt/ever-instance-agent`, `/opt/ever-mcp` or `/etc/ever-instance-agent` |
| IT-11 | `auditd` is running with the `ever.rules` set loaded (`auditctl -l` contains `-k ever-identity`) |
| IT-12 | `unattended-upgrades` is enabled for `-security` only, with `Automatic-Reboot "false"` |
| IT-13 | `kernel.unprivileged_bpf_disabled=1`, `kernel.kptr_restrict=2`, `kernel.dmesg_restrict=1`, `fs.protected_hardlinks=1`, `fs.protected_symlinks=1` |
| IT-14 | `/etc/ever-instance-agent/` holds only `trust/`, `egress-base.txt`, `runtimes.json` and `image-version` (no `enroll.toml`, no `config.toml`); `gitleaks detect --no-git -s /` over the image filesystem finds nothing outside an allowlist for `/usr/share/doc` |
| IT-15 | `npx playwright@<ver> --version` works offline; headless Chromium launches as `agent` both on the host and inside rootless Docker |
| IT-16 | `tailscale version` matches; `tailscaled` is not logged in |
| IT-17 | `/etc/machine-id` is empty (it is regenerated on first boot) |
| IT-18 | image stage: `/srv`, `/home/agent` and `/var/lib/ever-instance-agent/{transcripts,recordings}` are empty, and `/var/lib/ever-instance-agent` holds only those two; all five are immutable (`lsattr -d` shows `i`), so nothing writes to the root disk where the data volume is mounted while it is closed (§8.1) |

### 4.6 Hardening (`80-hardening.sh`)

- `unattended-upgrades`: security pocket only, no automatic reboot. The instance agent reports `reboot_required` (to Ever Ops in its health frame, and to Ever One through node-exporter's `node_reboot_required`), and Ever Ops schedules the reboot in the engagement's maintenance window (§7.7), because only Ever Ops knows whether the instance is `working`. A reboot loses the tmpfs identity by design, so Ever Ops follows it with `:rejoin` (IA §3.3, Q-NEW-I7).
- `openssh-server` purged. Operators get in only through Tailscale SSH (`tailscale up --ssh`, users `operator` and `ever-ops`, §6.2) or, from Phase 2, the Fleet web terminal (IA §12). Password authentication is impossible: no passwords are set, and `ssh_pwauth: false`.
- `ufw default deny incoming` and `ufw default allow outgoing`. Outgoing traffic is then restricted per uid by `inet ever_egress` (§6.3). The two rule sets are separate nftables tables, and a packet must pass both.
- auditd rules in `files/audit/ever.rules`:
  - watches on `/etc/passwd /etc/shadow /etc/group /etc/sudoers /etc/sudoers.d` (`-k ever-identity`);
  - watches on `/etc/ever-instance-agent /etc/nftables.conf /etc/nftables.d /etc/unbound /var/lib/tailscale` (`-k ever-config`);
  - watches on `/opt/ever /opt/ever-instance-agent /opt/ever-mcp` (`-k ever-runtime`);
  - `init_module finit_module delete_module` (`-k ever-modules`) and `mount umount2` (`-k ever-mount`);
  - `execve` of setuid binaries by `auid>=1000` (`-k ever-setuid`);
  - `clock_settime adjtimex` (`-k ever-time`).

  Vector ships the audit log.
- AppArmor in enforce mode, with profiles for `rootlesskit`, Chromium (Playwright) and `ever-instance-agent`.
- The IT-13 sysctls, plus `kernel.yama.ptrace_scope=2`, `hidepid=2` on `/proc` (IA §11.6), `net.ipv4.conf.all.rp_filter=1`, `net.ipv4.conf.all.accept_redirects=0` and `net.ipv6.conf.all.accept_redirects=0`; `/tmp` as tmpfs with `nodev,nosuid`.
- `systemd-coredump` storage disabled (`Storage=none`), so core dumps cannot keep secrets on disk.
- Root password locked. `cloud-init` modules limited to `write_files`, `runcmd`, `growpart`, `resizefs` and `set_hostname`.

### 4.7 Versioning and rollout policy

| Rule | Value |
|---|---|
| Build cadence | monthly (`YYYY.MM`), plus `.N` rebuilds for security fixes |
| Channels | `canary` → `stable`, marked with the `one.ever.co/channel` label on the snapshot/template. Exactly one image per channel per env; promotion moves the label. |
| Canary use | agent-release eval runners and new **trial** instances only |
| Promotion to stable | after ≥ 7 days on canary, ≥ 20 green eval runs across ≥ 3 agents **covering each of the four runtimes** and each image format in use (§4.1), and zero incidents attributed to the image. An Ever One staff member with `image.promote` promotes it, and that person must not be the PR author. The image is shared by every tenant; tenants cannot ship their own images (their content arrives as release bundles). |
| Formats | every version exists in every format of §4.1; the channel label moves for all formats together; tenant-owned and self-hosted targets import the signed artefacts (§2D) |
| New paid instances | always `stable` at provisioning time; the machine pins that version and the Provisioner API reports it (`MachineView.image_version`) so Ever Ops can show it |
| Running instances | a new image **never** changes them. Only `instance.upgrade_image` moves them, in their maintenance window. |
| Support window | an image version is supported for 90 days after its successor reaches stable. After that, `EverInstanceImageDrift` fires, Ever One emits `machine.image_drift`, and Ever Ops schedules `:upgrade-image` for the next window and notifies the customer 7 days ahead. |
| Critical CVE (CVSS ≥ 9 or exploited in the wild, reachable on our images) | `.N` rebuild within 24 h, 24 h on canary, then stable. Upgrades are mandatory within 72 h, and the window is ignored once the client has been told. If no fix exists, mitigate by pushing config through the instance agent. |
| Retention of old images | keep the last 3 stable versions and every version an instance still pins. `image.gc` deletes older ones; images are build artefacts that can be rebuilt from Git. |

---

## 5. cloud-init contract

### 5.1 What user-data carries (Hetzner; the same document on every backend)

User-data is exactly the following document. The provisioner renders it (≤ 4 KiB) from the `MachineSpec` (§2A.3: `instance_id`, `mode`, the write-only `enrollment.token`) and the caller's registered `runtime_api_public_url` (the caller's public enrollment base, §2A.1, A8; Ever Ops: `https://ops-instance.ever.co`), and validates it against a JSON schema before the API call. Proxmox delivers it through the guest agent (§5.3), Kubernetes through a short-lived Secret (§3.8); the file is always `/etc/ever-instance-agent/enroll.toml` (IA §2.3):

```yaml
#cloud-config
# ever-agent user-data v1. Contains no secret except a single-use, 15-minute enrollment token.
hostname: ag-m1n0p5k7az
preserve_hostname: false
ssh_pwauth: false
disable_root: true
package_update: false
package_upgrade: false
write_files:
  - path: /etc/ever-instance-agent/enroll.toml
    owner: root:root
    permissions: "0600"
    content: |
      platform_url = "https://ops-instance.ever.co"  # the caller's Runtime API (Ever Ops); key name kept for IA
      instance_id = "ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ"
      token = "etie_<base64url>"
      mode = "production"            # production | trial | eval
```

The file format is IA §2.3. `ever-instance-agent.service` starts on boot, finds `enroll.toml`, and runs the enroll step (IA §3.2); no `runcmd` is needed.

| Field | Purpose | Secret? |
|---|---|---|
| `instance_id` | opaque id; it must match the token's binding | no |
| `token` | one-time credential, 15-minute TTL, bound to the provider server id (Hetzner metadata `instance-id`, Proxmox SMBIOS serial, IA §3.1). On Hetzner, this spec adds a check of the request's source IPv4 against the server's primary IPv4 (Q-NEW-P11). | **yes, single-use** |
| `platform_url` | enrollment base URL (the caller's Runtime API; Ever Ops' for Ever Ops instances) | no |
| `mode` | `production` \| `trial` \| `eval` | no |

The token is minted by Ever Ops, which stores only its hash; Ever One passes it through to user-data and keeps no copy (§2A.3). The image version is not in user-data: the VM reports it from `/etc/ever-instance-agent/image-version` in the enroll request; Ever Ops forwards it on `:issue-identity`, and Ever One refuses a version that does not match the `machines` row (Ever Ops then answers `401 enrollment_refused` with reason `image_mismatch`, IA §3.3).

### 5.2 What user-data must never carry

User-data never carries any of the following:

- Tailscale auth keys;
- OpenBao tokens;
- LLM provider keys or `etlp_` tokens;
- GitHub tokens or App keys, chat or tracker tokens;
- LUKS keys, archive keys, mTLS private keys, SSH private keys;
- API tokens for Hetzner, Proxmox or Cloudflare, or webhook secrets;
- **any client data or client-identifying string** (names, domains, repo names, e-mails), and no tenant (agency) name either;
- agent prompts or release contents;
- operator identities.

The reason: for the whole life of the server, any process on the VM can read user-data from the metadata service, and the provider stores it.

Compensating controls: nftables drops `169.254.169.254` for every uid except root (used only by the enroll oneshot; the supervisor `ever-agent` is blocked too, IA §11.2); the enrollment token is consumed on first use, so later reads are worthless; `enroll.toml` is deleted after a successful enroll.

### 5.3 Proxmox delivery

(Kubernetes delivery is in §3.8.) On Proxmox, the template's cloud-init drive carries only the hostname and `ipconfig0=ip=dhcp`. The SMBIOS serial is set to the instance id (§3.6). The provisioner writes `enroll.toml` (same content as on Hetzner) through the QEMU guest agent (`agent/file-write`) after boot; the supervisor waits up to 10 min for the file. Once the instance has enrolled, the provisioner removes the cloud-init drive (`config {delete:"ide2"}`). Proxmox has no source-IP check, because every VM leaves through the node's SNAT; the SMBIOS binding and the 15-minute TTL remain.

### 5.4 Enrollment exchange

The enrollment request, response and error set are defined **once, in IA §3.3**: the token travels in the request body with the CSR and `host_facts`; the response carries the certificate, the `bao_role` for the secrets-edge cert login and the signed `egress_policy`, `fleet` and `volume` sections; every failure is `401 {"error":"enrollment_refused","reason":…}`; 10 requests per minute per source IP. The public endpoint is the **caller's** (Runtime API; Ever Ops' at `https://ops-instance.ever.co` for Ever Ops instances); the identity material is **Ever One's**. The split (written for Ever Ops; any caller follows it):

1. The VM calls Ever Ops `POST {platform_url}/v1/instance/enroll`.
2. Ever Ops checks the token (hash, TTL, unused, bound server id, instance state) and consumes it.
3. Ever Ops calls Ever One `POST /v1/machines/{machine_id}:issue-identity` (§2A.3) with the CSR, the
   provider server id the VM claimed, the request's source IP and the image version. Ever One
   checks them against its `machines` row (server id, Hetzner primary IPv4, image version, state
   `running`, no identity issued yet unless `reenroll`), signs the CSR with the Instance CA
   (`pki_instances`), sets the OpenBao role's `token_bound_cidrs` once the device appears, mints the
   Tailscale auth key (P6) and returns the material. Any mismatch → `409 conflict` with the failed
   check, which Ever Ops turns into `401 enrollment_refused` with the matching reason code (IA §3.3) and a
   needs-a-look `enroll.binding_mismatch`.
4. Ever Ops adds its own items (release, signed egress policy, Fleet code, mode, agent pin), signs the
   whole response (`Ever-Signature`, its key, trust anchor baked by §4.3) and returns it.

What provisioning contributes to the response:

| Item | Value (IA) | Owner · used by provisioning for |
|---|---|---|
| mTLS cert | SPIFFE-style URI SAN **`spiffe://one.ever.co/instance/<id>`** (Ever One's trust domain; the only SAN issued and accepted), **7-day TTL, renewed at ⅔ of its lifetime** (IA §3.3–§3.4; renewals relayed by the caller to `:renew-identity`); key on tmpfs (IA §3.3) | Ever One (Instance CA) · revocation on destroy/hibernate (§7.4 H1, §7.8 D5) |
| `tailscale_auth_key` | single-use, preauthorized, tags `tag:agent-instance` + `tag:ai-p-<tenant short10>`, 15 min | Ever One · minted at P6; the device id is recorded for deletion |
| `bao_role` | `instance-<id>` cert-auth role, `token_bound_cidrs` = tailnet IP | Ever One · P3 writes the `volume` (VM guests) and `archive` items (and the inference gateway mints and writes `llm`) before the server exists |
| `volume` | `{encryption: luks, device_hint}` on VM guests; `{encryption: csi}` on `sandbox` pods (nothing to unlock, §3.8) | Ever One · tells the runtime whether the root `unlock` step runs (IA §2.4, §11.7) |
| `release` | presigned bundle URL + sha256 + signature | Ever Ops · P8 waits for `instance.ready` |
| `endpoints` | `instance-api` (Ever Ops, `tag:runtime-api`), `gateway` (Ever Ops), `llm` (inference gateway), `bao-edge` tailnet names | both · must match the tags in §6.2 |

The Tailscale key appears only in this response, sent over TLS to a caller holding the one-time token; Ever Ops relays it without storing or logging it. The machine uses it within seconds: `tailscale up --auth-key=… --hostname=ag-<short10> --ssh --advertise-tags=tag:agent-instance,tag:ai-p-<tenant short10>` (on gVisor pods with `--tun=userspace-networking`, §3.8).

---

## 6. Network

### 6.1 Tailscale tags

The tailnet is Ever One's (A9). Ever Ops' services join it with their own tags.

| Tag | Who carries it | Side | Owner |
|---|---|---|---|
| `tag:agent-instance` | every agent VM | Ever One | `tag:provisioner` (the provisioner's OAuth client) |
| `tag:ai-p-<tenant short10>` | every agent machine of that tenant (Ever Ops provider), next to `tag:agent-instance` (§2B) | Ever One | `tag:provisioner` |
| `tag:quarantine` | an agent VM under incident (replaces `tag:agent-instance` and the provider tag) | Ever One | `tag:provisioner`, `group:sec-admins` |
| `tag:session-broker` | Ever Ops' operator session broker (console "Open session", web terminal relay; IA §12) | Ever Ops | `group:ever-ops-admins` |
| `tag:runtime-api` | Ever Ops' `instance-api`: link, meter, diary, cert renew relay, secret lease (IA §7–§9) | Ever Ops | `group:ever-ops-admins` |
| `tag:gateway` | Ever Ops' connector gateway, instance-facing API | Ever Ops | `group:ever-ops-admins` |
| `tag:ever-ops` | Ever Ops' api and worker as **callers** of the Provisioner API and the inference gateway's control API | Ever Ops | `group:ever-ops-admins` |
| `tag:caller-<name>` | future callers (Ever Apps hosting, Ever Zero) — the same rights as `tag:ever-ops`; the APIs scope them to their own tenants (§2A.1) | the caller | its admins group |
| `tag:provisioner-api` | the provisioner's HTTP service (§2A) | Ever One | `group:sec-admins` |
| `tag:inference-gateway` | the inference gateway (`llm`, [IG](inference-gateway-spec.md) §2) | Ever One | `group:sec-admins` |
| `tag:platform` | `bao-edge` (IA §4.3), Loki push | Ever One | `group:sec-admins` |
| `tag:monitoring` | the vmagent that scrapes instances (IA §10.1) | Ever One | `group:sec-admins` |
| `tag:ssh-recorder` | `tsrecorder` for Tailscale SSH sessions | Ever One | `group:sec-admins` |
| `tag:provisioner` | the provisioner's identity for the Tailscale API (an OAuth client, not a device) | Ever One | `group:sec-admins` |

The policy of §6.2 is the single source of the ACL (`deploy/tailscale/policy.hujson` in `ever-co/one`); IA §11.1 summarises what it lets an instance reach: `tag:runtime-api` + `tag:gateway` (Ever Ops) and `tag:inference-gateway` + `tag:platform` (Ever One).

### 6.2 ACL policy

The policy lives in `deploy/tailscale/policy.hujson` (Ever One) and is applied by CI through the Tailscale API. The per-tenant blocks are **generated** by the same CI from `deploy/tailscale/providers.toml` (one entry per tenant, i.e. per Ever Ops provider: `short10`, whether its operators get direct Tailscale SSH, the operator e-mails if so), which the provisioner updates through a PR when a caller onboards a tenant (§2B rule 4). A self-hosted installation keeps the same file in its own deployment (§2D). Changes need review from `group:sec-admins`, and the policy's `tests` must pass. Example with a provider whose operators have direct SSH (short id `q2v6t4m1n0`) and a provider that uses the broker only (`a8k3z7w2p1`):

```hujson
{
  "groups": {
    "group:sec-admins":            ["<ever-id-email-1>", "<ever-id-email-2>"],
    "group:ever-ops-admins":       ["<ever-ops-admin-emails>"],
    // generated per provider with direct SSH (providers.toml: direct_ssh = true)
    "group:ops-p-q2v6t4m1n0":      ["<provider-operator-emails>"]
  },
  "tagOwners": {
    "tag:agent-instance":          ["tag:provisioner"],
    "tag:ai-p-q2v6t4m1n0":         ["tag:provisioner"],   // generated per provider
    "tag:ai-p-a8k3z7w2p1":         ["tag:provisioner"],   // generated per provider
    "tag:quarantine":              ["tag:provisioner", "group:sec-admins"],
    "tag:session-broker":          ["group:ever-ops-admins"],
    "tag:runtime-api":             ["group:ever-ops-admins"],
    "tag:gateway":                 ["group:ever-ops-admins"],
    "tag:ever-ops":                ["group:ever-ops-admins"],
    "tag:provisioner-api":         ["group:sec-admins"],
    "tag:inference-gateway":       ["group:sec-admins"],
    "tag:platform":                ["group:sec-admins"],
    "tag:monitoring":              ["group:sec-admins"],
    "tag:ssh-recorder":            ["group:sec-admins"],
    "tag:provisioner":             ["group:sec-admins"]
  },
  "acls": [
    // Instances reach exactly the Ever Ops runtime services and the Ever One services, on 443 only (plus Loki push).
    { "action": "accept", "src": ["tag:agent-instance"], "dst": ["tag:runtime-api:443"] },       // Ever Ops instance-api (link, meter, diary, lease)
    { "action": "accept", "src": ["tag:agent-instance"], "dst": ["tag:gateway:443"] },           // Ever Ops gateway instance API (events, actions, git token)
    { "action": "accept", "src": ["tag:agent-instance"], "dst": ["tag:inference-gateway:443"] }, // inference gateway (mTLS + etlp_ token)
    { "action": "accept", "src": ["tag:agent-instance"], "dst": ["tag:platform:443,3100"] },     // bao-edge, Loki push
    // Ever Ops calls Ever One's control APIs; instances never do.
    { "action": "accept", "src": ["tag:ever-ops"], "dst": ["tag:provisioner-api:443", "tag:inference-gateway:9443"] },
    // Monitoring scrapes node-exporter and the supervisor's /metrics (IA §10.1).
    { "action": "accept", "src": ["tag:monitoring"], "dst": ["tag:agent-instance:9100,9469"] },
    // Operators → instances: Tailscale SSH only (recorded), per provider. Generated per provider with direct SSH.
    { "action": "accept", "src": ["group:ops-p-q2v6t4m1n0"], "dst": ["tag:ai-p-q2v6t4m1n0:22"] },
    // Ever Ops' session broker reaches every instance; it enforces provider/operator scoping itself.
    { "action": "accept", "src": ["tag:session-broker"], "dst": ["tag:agent-instance:22"] },
    { "action": "accept", "src": ["group:sec-admins"], "dst": ["tag:agent-instance:22", "tag:quarantine:22"] },
    // SSH recordings.
    { "action": "accept", "src": ["tag:agent-instance", "tag:quarantine"], "dst": ["tag:ssh-recorder:80"] },
    // Quarantined instances: recorder + log shipping only.
    { "action": "accept", "src": ["tag:quarantine"], "dst": ["tag:platform:3100"] }
  ],
  "ssh": [
    // Generated per provider with direct SSH.
    { "action": "check", "src": ["group:ops-p-q2v6t4m1n0"], "dst": ["tag:ai-p-q2v6t4m1n0"],
      "users": ["operator"], "checkPeriod": "12h", "recorder": ["tag:ssh-recorder"], "enforceRecorder": true },
    { "action": "accept", "src": ["tag:session-broker"], "dst": ["tag:agent-instance"],
      "users": ["operator"], "recorder": ["tag:ssh-recorder"], "enforceRecorder": true },
    { "action": "check", "src": ["group:sec-admins"], "dst": ["tag:agent-instance", "tag:quarantine"],
      "users": ["ever-ops"], "checkPeriod": "1h", "recorder": ["tag:ssh-recorder"], "enforceRecorder": true }
  ],
  "tests": [
    { "src": "tag:agent-instance", "accept": ["tag:runtime-api:443", "tag:gateway:443", "tag:inference-gateway:443", "tag:platform:443"],
      "deny": ["tag:agent-instance:22", "tag:agent-instance:9469", "tag:session-broker:22", "tag:platform:5432", "tag:platform:8200",
               "tag:provisioner-api:443", "tag:inference-gateway:9443", "tag:ever-ops:443"] },
    { "src": "tag:quarantine", "accept": ["tag:platform:3100"], "deny": ["tag:gateway:443", "tag:inference-gateway:443", "tag:platform:443", "tag:runtime-api:443"] },
    { "src": "tag:monitoring", "accept": ["tag:agent-instance:9100"], "deny": ["tag:agent-instance:22"] },
    { "src": "tag:session-broker", "accept": ["tag:agent-instance:22"], "deny": ["tag:inference-gateway:443", "tag:gateway:443", "tag:provisioner-api:443"] },
    { "src": "tag:ever-ops", "accept": ["tag:provisioner-api:443"], "deny": ["tag:agent-instance:22"] },
    // Cross-provider isolation: one provider's operators cannot reach another provider's machines.
    { "src": "<provider-operator-email>", "accept": ["tag:ai-p-q2v6t4m1n0:22"], "deny": ["tag:ai-p-a8k3z7w2p1:22", "tag:quarantine:22"] }
  ]
}
```

Tailscale denies by default, so **no instance can reach another instance**, whatever its tenant or target. **Metrics are scraped over the tailnet**: only `tag:monitoring` reaches `:9100` (node-exporter) and `:9469` (the supervisor's `/metrics`, which binds on the machine's tailnet address and on loopback only, IA §10.1); nothing scrapes from outside the tailnet. The ACL is not the only authorization between an instance and the services:

- every Runtime API, bao-edge, gateway and inference gateway call also requires the instance's mTLS cert (issued by Ever One's Instance CA, trusted by Ever Ops' and Ever One's services alike);
- each server checks that the tailnet source IP belongs to the device registered for that instance (`tailscale whois`, and `token_bound_cidrs` on the OpenBao role); Ever Ops gets the device id from `MachineView.tailnet` (§2A.3).

Quarantine (kill switch `isolate`; Ever Ops calls `:quarantine`, §2A.3) swaps `tag:agent-instance` and the provider tag for `tag:quarantine` through the Tailscale API and calls `isolate_network(Quarantine)` on the backend (on Kubernetes the instance's network policy shrinks to the quarantine paths; §3.1 has the row per backend). The device keeps only log shipping, the recorder and security-admin SSH.

Who gets direct Tailscale SSH: `group:sec-admins` (break-glass `ever-ops`) and the operators of tenants whose `providers.toml` entry says `direct_ssh = true` (default `false`). Every other tenant's operators open sessions only through Ever Ops' session broker, which records and scopes them (Q-NEW-P15). Automated instances (`managed = false`) have no assigned operator; the broker refuses operator sessions on them except for the provider's admins in an incident, and break-glass stays with `group:sec-admins`.

### 6.3 Egress allowlist per instance

The VM-side mechanism is IA §11.2:

- nftables table `inet ever_egress`, default drop;
- `unbound` answers only for allowlisted names and adds the resolved addresses to the nft sets `allow4`/`allow6`;
- uids `agent` and `eval`, and the rootless-Docker bridge, may reach only TCP 443 on those sets, plus the local relay and runtimes;
- every harness environment also goes through the **`ever-egress` CONNECT proxy** (`127.0.0.1:3128`, uid `ever-egress`, IA §11.2), which enforces the same signed allowlist by host/SNI; tools that ignore the proxy still meet the nftables sets, so the two layers agree on one list;
- **exact names, no wildcards**;
- every drop is counted and feeds the `egress.denied` alert.

This spec adds the outer layer, the provider firewall (§3.5) or the Proxmox firewall (§3.6), which filters ports, not domains. It also fixes the **content** of the lists:

| Set | Names (exact) | Where it lands |
|---|---|---|
| `os` | `archive.ubuntu.com`, `security.ubuntu.com`, `mirror.hetzner.com` | root/apt only (not in the agent's sets) |
| `github` | `github.com`, `api.github.com`, `codeload.github.com`, `objects.githubusercontent.com`, `raw.githubusercontent.com`, `release-assets.githubusercontent.com`, `ghcr.io`, `pkg-containers.githubusercontent.com` | `egress-base.txt` (IA base list) |
| `registries` | `registry.npmjs.org`, `registry.yarnpkg.com`, `pypi.org`, `files.pythonhosted.org`, `crates.io`, `index.crates.io`, `static.crates.io`, `static.rust-lang.org`, `mise.jdx.dev`, `nodejs.org` | `egress-base.txt` |
| `registries-extra` | `proxy.golang.org`, `sum.golang.org`, `registry-1.docker.io`, `auth.docker.io`, `production.cloudflare.docker.com`, `repo.maven.apache.org`, `api.nuget.org` | the agent manifest's `[machine].egress_allow`, only for agents that need them |
| `browsers` | `cdn.playwright.dev`, `playwright.download.prss.microsoft.com`, `playwright.azureedge.net` | `[machine].egress_allow` of agents tagged `playwright` |
| `time` | `time.cloudflare.com` | `egress-base.txt` (chrony, IA §9.3) |
| `fleet` | the Ever Works Fleet hub host (config `FLEET_HUB_HOST`) | the supervisor only (root rules) |
| `client` | per engagement: the customer's staging URL, docs site or package registry, each approved by the customer owner **and** the lead operator in Ever Ops' customer app (automated instances: the customer owner and the provider's admin) | `config.update.egress_allow` (IA §7.1), signed and sent by Ever Ops |

Changes to `egress-base.txt` are image changes (PR + rebuild in `ever-co/one`). Changes to `client`, and the agent-specific sets taken from the release manifest, are Ever Ops': `policy.edit` actions, audited and visible to the customer. Ever One owns the base list and the provider firewall; Ever Ops owns everything engagement- or agent-specific.

**Never allowlisted for the agent uid:**

- LLM vendor APIs (`api.anthropic.com`, `api.openai.com`, `openrouter.ai`, …); LLM traffic goes only through the inference gateway;
- runtime update and telemetry hosts;
- paste sites and generic file hosts;
- e-mail ports.

### 6.4 DNS

`unbound` on `127.0.0.1:53` is the only resolver (`/etc/systemd/resolved.conf`: `DNS=127.0.0.1`, `DNSStubListener=no`). Upstreams are the provider resolvers allowed by §3.5; the tailnet domain is forwarded to `100.100.100.100`. Names outside the allowlist get NXDOMAIN (IA §11.2), which closes the DNS-tunnel exfiltration path. nftables drops port 53 to anything but `127.0.0.1` for every uid except `unbound` and `tailscaled`. The Hetzner firewall also lets DNS reach only the provider resolvers.

### 6.5 Inbound

None from the internet: no public listener, no port forwards, no Hetzner load balancers, no floating IPs. Over the tailnet, only recorded Tailscale SSH (operators) and the monitoring scrape reach the instance. From Phase 2, operator sessions also arrive through the Fleet session daemon's **outbound** link (IA §12).

---

## 7. Lifecycle automation (worker jobs)

### 7.0 Who runs which step

The step ids below are shared with the sibling specs, which cite them.
Each lifecycle is **two cooperating jobs**: an `instance.*` job in the caller, **Ever Ops**
(engagement, customer, release, runtime drain, operator, approvals) and a `machine.*` job in **Ever One**
(provider calls, keys, tailnet, volumes, exports, wipe), joined only by Provisioner API calls (§2A)
and events (§2A.4). "Worker" in a step means the side named here.

| Steps | Ever Ops (`instance.*` job) | Provisioner API call | Ever One (`machine.*` job) |
|---|---|---|---|
| **Provision** P1 | engagement active, **customer** quota and trial rules (§9.2), release resolved, residency from the customer; register the instance on the inference gateway (IG §3.2: budget, routing, tenant/client/group, labels, `managed`); state → `provisioning` | `POST /v1/machines` (or `/v1/batches`, §7.10) | **tenant** quota, target policy → target (§2C), capacity, residency → locations, size (§9.1), `resolve_image`, `machines` row (`mch_`) |
| P2 | mint the enrollment token, keep its hash | token travels write-only in `MachineSpec.enrollment` | — |
| P3–P4, P6 | — | — | OpenBao role, volume/archive keys, volume; `create()`; Tailscale key (held until `:issue-identity`) |
| P5 | on `machine.running`, bind its token to `provider_server_id` (+ IPv4 on Hetzner) | event `machine.running` | — |
| P7 | consume the token on `/v1/instance/enroll`, state → `enrolling` | `:issue-identity` | sign CSR, release the Tailscale key, set `token_bound_cidrs`; `machine.identity_issued`, then `machine.ready` |
| P8–P9 | wait for the runtime's `instance.ready` (release, smoke eval) | — | — |
| P10–P12 | **Ever Ops only**, after `machine.ready`: workspace, routes, operator assignment (none for an automated instance), kickoff brief | — | — |
| P13 | state → `ready` | — | Proxmox: remove the cloud-init drive after `machine.identity_issued` |
| **Pause** S1–S5 | guard, drain, meter close, memory mirror, telemetry flush | — | — |
| S6, H0–H1 | state → `paused`/`suspended` after the event; before hibernation, the verified export (H0) | `:stop`; later `:start` + `/exports` + `:complete` + `:stop` (H0) and `:hibernate {export_id}` | power off; hibernate only after the verified export (detach, destroy server, delete device, revoke cert, destroy audit row); on Kubernetes hibernate = stop, no export (§3.8) |
| **Resume** R1, R3–R4 | guard (ledger, suspension override), health, state | `:start` or `:resume` (with a fresh enrollment token for hibernated) | R2a power on / R2b recreate with the pinned image and reattach |
| **Snapshot** E1–E4 | asks the runtime to export and relays the upload URLs; records the snapshot | `POST /v1/machines/{id}/exports`, `POST /v1/exports/{id}:complete`; `:snapshot` for root/forensic | presign into the archive bucket; verify with the instance identity; provider snapshots |
| **Upgrade** U1–U2, U7 | window, drain, re-point routes and the Fleet node, state | `:upgrade-image`, then `:cutover` | U3 safety export (with Ever Ops' runtime), U4–U6 new machine, volume move, verify; U8 retire |
| **Destroy** D1–D4, D7 | approval, drain, final export request (the engagement's `retention_days`), freeze memory, state, e-mail | `:destroy {export_id}`, `/exports` + `:handover` | D5 machine part (cert, Tailscale device; Ever Ops deregisters the instance on the inference gateway itself), D6 delete compute and volume only after the export is verified, destroy audit row |
| **Wipe** W1, W4, W6 | legal hold, memory repo, state + report to the customer | `POST /v1/instances/{id}:wipe` | W2 export objects, W3 crypto-shred, W5 verification (§8.5) → `wipe.completed` |
| **Reconcile** (§7.9) | heartbeat-lost handling, meter stop | events `machine.unhealthy`, `machine.image_drift` | provider/tailnet/image checks, orphans |

### 7.1 State machine and timings

The instance states are **Ever Ops'**; the machine sub-states are added by this spec and are **Ever One's** (`MachineView.state`). "Billed to the client" is Ever Ops' metering; "Provider cost" is what Ever One's cost report (§9.3) attributes to the instance.

| Instance state | Machine sub-state | Billed to the client | Provider cost | Entered by | Target timing |
|---|---|---|---|---|---|
| `requested` | none | no | none | engagement/trial approval (automated agents at once; operated agents' trials and hires at the operator's scheduled slot) | provisioning starts ≤ 30 s |
| `provisioning` | `creating` → `running` | no | full | `instance.provision` | ≤ 2 min to `running` |
| `enrolling` | `running` | no | full | VM boot | ≤ 3 min to `ready` |
| `ready` | `running` | no | full | smoke eval passed | **requested → ready p95 ≤ 6 min (Hetzner), ≤ 8 min (Proxmox, Kubernetes `vm`), ≤ 5 min (Kubernetes `sandbox` pods); hard timeout 20 min** (= IA's `enrolling` limit) |
| `working` | `running` | **yes** | full | first task | — |
| `waiting` | `running` | no | full | harness blocked | — |
| `paused` | `stopped` (until `hibernate_after`), then `hibernated` | no | stopped: full; hibernated: volume only | `instance.pause` | pause ≤ 3 min; hibernate after **72 h** paused (Q-NEW-P1), only after a verified export (§7.4 H0) |
| `suspended` | `stopped`, then `hibernated` after **24 h** (same export rule) | no | as above | hours balance at 0 (no hours left from Ever Now purchases) | client and operator (automated: the provider's escalation contact) notified on entry |
| `archiving` | `deleted` (data export retained) | no | object storage only | engagement ended / `instance.destroy` | export ≤ 1 h; retention = the engagement's **`retention_days`** (7–180, default 30) |
| `destroyed` | `deleted`, data wiped | no | none | wipe verified | wipe report ≤ 24 h after retention ends |
| `failed` | any | no | any | any step | a needs-a-look item at once |

Automatic transitions (Ever Ops scheduler `instance.timers`, every 5 min; each one ends in the Provisioner API calls of §7.0):

| Timer | Default | Action |
|---|---|---|
| idle auto-pause | `ready`/`waiting` with no task activity for **8 h** (Q-NEW-P5) | `instance.pause{reason:idle}` |
| hibernate paused | `paused` + `stopped` for 72 h | `instance.pause{hibernate:true}` (steps H0–H1) |
| hibernate suspended | `suspended` + `stopped` for 24 h | same |
| suspended too long | `suspended` for 30 days | needs-a-look to the lead operator (automated: the provider's admin): archive or extend (never archived automatically) |
| archive retention | `archiving` + the engagement's `retention_days` (7–180, default 30), no legal hold | `instance.destroy{mode:wipe_after_retention}` |
| trial end | trial hours used, or **30 days from the trial's scheduled start** (the trial pool's `expires_at`) | `instance.pause{reason:trial_end}`; the trial then archives like any engagement (§7.8), its export kept ≥ 7 days |
| reboot required | instance reports `reboot_required` | reboot inside the next maintenance window when not `working` |

### 7.2 Job conventions

These conventions hold on both sides (each side has its own database; neither reads the other's tables).

- Job rows: `jobs(kind, payload jsonb, idem_key, attempt, run_after, status, last_error, created_by)`. On Ever One, `created_by` is the caller (`ever-ops`) plus Ever Ops' `Idempotency-Key`.
- One lifecycle job per instance at a time. The lock is `instance_locks(instance_id PK, job_id, acquired_at)` in Ever Ops and `machine_locks(instance_id PK, pjob_id, acquired_at)` in Ever One (keyed by instance, so a hibernate-recreate cannot race a destroy), acquired with `INSERT … ON CONFLICT DO NOTHING`; a second job waits (`run_after += 30 s`), and a second Provisioner API request gets `409 conflict`.
- Each step writes `job_steps(job_id, step, status, started_at, finished_at, attempt, error_code, detail jsonb)`. On retry, a step already `done` is skipped.
- Every instance state change (Ever Ops) is an optimistic `UPDATE agent_instances SET state=… WHERE id=… AND state=<expected>`, followed by an outbox event `instance.state_changed {instance_id, from, to, reason, job_id, at}` and an `AuditEvent`. Every machine state change (Ever One) is the same pattern on `machines`, followed by the §2A.4 event.
- Every job emits `co_instance_job_duration_seconds{job,result}` and `co_instance_job_step_failures_total{job,step,code}`.
- Each step gets 3 attempts unless its table says otherwise. The provider plugin's own retries (§3.4) happen inside one attempt. After the last attempt, the job runs its compensation and ends `failed`.

### 7.3 `instance.provision` (Ever Ops) + `machine.provision` (Ever One)

Input of Ever Ops' job (Ever One receives the `MachineSpec` of §2A.3 derived from it; `release`,
`requested_by` and the customer's name never cross):

```json
{ "instance_id": "ins_…", "engagement_id": "eng_…", "client_id": "org_…", "provider_id": "prv_…",
  "team_engagement_id": null, "agent_slug": "juno-caldris",
  "release": "juno@1.4.0", "backend": "auto|k8s|hetzner|proxmox|nodes", "target_id": null, "region": "eu",
  "size_class": null, "image_channel": "stable|canary", "image_version": null,
  "trial": false, "managed": true, "requested_by": "usr_…|system" }
```

| Step | What | Timeout | Retries | Compensation if a later step fails |
|---|---|---|---|---|
| P1 `validate` | Ever Ops: state `requested`, customer quota (§9.2), then `POST /v1/machines`. Ever One: tenant quota (§9.2), target policy → target (§2C), target capacity and limits; residency → locations; size from the manifest's `[machine]` and §9.1; `resolve_image` for the target's image format; insert the `machines` row (`mch_`, with `target_id`); state → `provisioning` | 10 s | 0 | state → `failed` |
| P2 `mint_enrollment` | Ever Ops (before the API call): 32 random bytes → `etie_…`; store the SHA-256 with `expires_at = now + 15 min` (IA §3.1) | 1 s | 3 | mark the token revoked |
| P3 `create_volume` | create the OpenBao role `instance-<id>` and policy (IA §4.3); generate the volume key and the archive key pair (§8.2, §8.4) and write `kv-instances/<id>/volume` and `kv-instances/<id>/archive` (public recipient), plus the private identity to the Ever One-only path; check that the inference gateway has minted the instance's `etlp_` token into `kv-instances/<id>/llm` (IG §3.1; the gateway mints and rotates it) — Ever Ops registers the instance on the gateway (IG §3.2) before it calls `POST /v1/machines`, so a missing item fails P3 with `422 invalid_request`; `attach_volume(None, CreateAndAttach{agv-…, disk_gb, location})` (Hetzner: volume only, attached in P4; Proxmox: done after the clone) | 60 s | 3 | destroy the empty volume, delete the role and keys |
| P4 `create_machine` | `create()` with the user-data (§5) | 120 s, then up to 180 s waiting for `Running` | 3 (next location on capacity errors) | destroy the machine |
| P5 `bind_server` | Ever One records the provider server id (and, on Hetzner, the primary IPv4) and emits `machine.running`; Ever Ops binds its token to them for the source-IP check | 5 s | 3 | — |
| P6 `tailscale_key` | create a single-use auth key (15 min, `tag:agent-instance` + `tag:ai-p-<provider short10>`) through the Tailscale API; keep it encrypted until `:issue-identity` returns it | 10 s | 3 | delete the key |
| P7 `await_enroll` | Ever Ops: state → `enrolling` once the token is consumed and `:issue-identity` succeeded; wait for the link `hello` (IA §3.2). Ever One: `machine.ready` once the device is online and bao-edge saw the role log in and read `volume` | 300 s from `Running` | 0 | revoke the cert serials, delete the Tailscale device |
| P8 `await_ready` | the instance agent has logged in through bao-edge, opened LUKS on `/srv` (`kv-instances/<id>/volume`), fetched and verified the release, installed MCP servers and toolchains, and run the smoke eval (IA §10.4) → `instance.ready` | 600 s | 0 | — |
| P9 `smoke_eval` | covered by P8 (IA runs it); Ever Ops records the result and its token use (≤ 50 k tokens, read back from the inference gateway under the eval cost centre) | — | — | — |
| P10 `attach_workspace` | **Ever Ops**: write the instance config (GitHub App installation id, allowed repos); the instance agent clones each repo through the git path into `/srv/workspace/<owner>/<repo>` (IA §5) | 600 s | 2 | remove the clones (the volume is new) |
| P11 `bind_routes` | **Ever Ops**: create `routes` rows (connection ↔ instance) for the engagement's connections | 5 s | 3 | delete the routes |
| P12 `assign_operator` | **Ever Ops**: default the engagement's lead operator, who must be certified for the agent; for an **automated** instance (`managed = false`) no operator is assigned and Ever Ops records the provider's escalation contact instead; create the needs-a-look item "kickoff brief" (automated: the lead or the provider writes it) | 5 s | 3 | — |
| P13 `finalize` | Proxmox: remove the cloud-init drive; state → `ready`; record `provision_duration` | 5 s | 3 | — |

The global hard timeout of 20 min covers P1–P9 and is enforced by Ever Ops (it calls `:destroy` with `reason: ProvisionFailed` when it expires); Ever One enforces its own 10-minute limit from `POST /v1/machines` to `machine.ready` and emits `machine.failed` on expiry. P10 has its own budget and does not block `ready` for repos larger than 2 GB: those keep cloning in the background and show as "cloning" in the Ever Ops customer app.

Compensation after any failure past P4:

1. Ever Ops: collect `ever-instance-agent doctor --json` (IA §2.2) through the link if it enrolled; otherwise record "no diagnostics".
2. Ever Ops calls `:destroy` (`reason: ProvisionFailed`); Ever One destroys the machine and the volume (they are new and empty, so no approval is needed). Ever One runs the same compensation on its own when its 10-minute limit expires, and reports `machine.failed`.
3. Ever Ops revokes its enrollment token and deregisters the instance on the inference gateway (IG `DELETE /control/v1/instances/{id}`, which revokes the gateway token); Ever One revokes the cert serials, the OpenBao role and the Tailscale device.
4. Ever Ops sets the state to `failed` and opens a needs-a-look item `provision_failed {step, code}` (the code comes from `machine.failed`).

The config key `KEEP_FAILED_MACHINES` is `false` in prod. In dev/stage it is `true`, which keeps a failed machine for 2 h for debugging.

Events: Ever Ops `instance.state_changed`, `instance.provision.step {step, status, duration_ms}`, `instance.enrolled`, `instance.ready`, `instance.provision_failed`; Ever One `machine.*` (§2A.4).

Metrics (Ever One; names and labels as in §10.1, registered in Ever Ops' metric registry):

- `co_instance_provision_duration_seconds{backend,isolation,region,result}` (histogram, buckets 60, 120, 180, 240, 300, 360, 480, 600, 900);
- `co_instance_provision_step_duration_seconds{backend,step}`;
- `co_instance_provision_failures_total{backend,step,code}`.

### 7.4 `instance.pause`

Input: `{instance_id, reason: client|operator|idle|suspension|trial_end|maintenance|incident, requested_by, hibernate: false}`.

| Step | What | Timeout | Retries | On failure |
|---|---|---|---|---|
| S1 `guard` | from `ready`/`working`/`waiting` (or from `paused`/`suspended` with `hibernate=true`) | — | — | reject |
| S2 `drain` | the instance agent stops accepting tasks and tells the harness to checkpoint: the task becomes `paused`, WIP is committed locally on `agent/<slug>/wip-<task>` (not pushed), and the harness stops | 120 s, then SIGTERM, then SIGKILL after 30 s | 0 | continue (forced) |
| S3 `meter_close` | final meter event `paused` (the meter stops) | 10 s | 3 | continue, and flag a meter gap for ledger review |
| S4 `memory_mirror` | push the client memory repo (§8.3) | 120 s | 2 | continue, needs-a-look `memory_mirror_failed` |
| S5 `flush_telemetry` | Vector flush and diary upload | 30 s | 1 | continue |
| S6 `power_off` | Ever Ops calls `:stop`; Ever One runs `stop(Graceful 90 s)`, then `Force`, and emits `machine.stopped` | 3 min | 3 | `failed` + needs-a-look |
| S7 `state` | → `paused`, or `suspended` when reason = suspension (client owner and operator notified) | — | — | — |
| H0 `pre_hibernate_export` (only with `hibernate=true`; **skipped on Kubernetes**, where hibernate = stop and nothing is destroyed) | export-before-destroy (A12): if no `export.verified` of the instance exists since it last left `running`, Ever Ops calls `:start`, runs §7.6 E1–E4 with the engagement's `retention_days` (7–180), then `:stop` again; these minutes are not billable | 70 min | 1 | stay `stopped`, needs-a-look `hibernate_export_failed`, retry on the next timer run; the server is never deleted without the export |
| H1 `hibernate` (only with `hibernate=true`) | Ever Ops calls `:hibernate {export_id}`; VM backends: Ever One checks the export is `verified`, then: detach the volume; `destroy(Machine, reason: Hibernate, export_ref)`; delete the Tailscale device; revoke the cert; destroy audit row (§7.8); machine sub-state → `hibernated`. Kubernetes: `stop()` only, PVC kept, sub-state `hibernated` (§3.8) | 5 min | 3 | stay `stopped` and retry on the next timer run |

When `reason=incident`, S2–S5 are skipped and the instance goes straight to S6 `Force` unless the security officer asked for a forensic snapshot first (§7.6); an incident machine is not hibernated or destroyed until its export rule is met (§3.2). Events: `instance.state_changed`, `instance.paused {reason}`, `instance.hibernated`. Metric: `co_instance_pause_duration_seconds`.

### 7.5 `instance.resume`

Input: `{instance_id, requested_by, override_suspension: false}`. A suspended instance resumes only when its hours balance is positive again (hours bought on Ever Now and imported by Ever Ops), or when the provider's admin or the lead operator sets `override_suspension` (audited).

| Step | What | Timeout |
|---|---|---|
| R1 `guard` | from `paused`/`suspended`; hours balance or suspension override, customer quota re-check (Ever Ops), tenant quota and target re-check (Ever One, on `:resume`; a hibernated machine returns to its sticky target, §2C step 6) | — |
| R2a `power_on` (stopped) | `:start` → `start()`; Ever Ops waits for the instance agent's heartbeat | 120 s |
| R2b `recreate` (hibernated) | `:resume` with a fresh Ever Ops enrollment token → P3 (keys exist, volume kept), P4–P8 with the **pinned** image version, plus `attach_volume(Attach)` of the kept volume. If the pinned image is retired, use the current stable and send the operator an `image_changed` note. Enrollment runs with `reenroll=true` (same instance id, new machine id), and LUKS `open`s the existing volume. | 6 min |
| R3 `health` | `doctor` and `git status` per repo; the smoke eval only after a re-create | 180 s |
| R4 `state` | → `ready` | — |

Compensation for R2b: detach the volume and keep it, destroy the new machine, set the state back to `paused`, and open a needs-a-look item. Metric: `co_instance_resume_duration_seconds{mode=power_on|recreate}`.

### 7.6 `instance.snapshot`

Input: `{instance_id, kind: data_export|root|forensic, reason, retention_days, requested_by}`. For a
`data_export` taken at offboarding (§7.8 D3) or before hibernation (§7.4 H0), `retention_days` is the
engagement's client setting (7–180, default 30); a safety export (§7.7 U3) keeps 7 days.

**`data_export`** is the canonical, restorable copy of client data, and the only archive: no VM- or
volume-level snapshot is ever the retained copy (Hetzner volumes have no snapshots,
A7, and VM-level backups are not used, A13). `root` and `forensic` below are debugging and
security artefacts with their own short retention.

- *Content.* A `tar` of `/srv/workspace`, `/srv/work`, `/srv/memory` and `/srv/state/home-agent` (the volume-backed `/home/agent`, §8.1), excluding caches (`.cache/`, `.npm/`, `.cargo/registry/`, `node_modules/`, `target/`, `.next/`, `dist/`) and `*.log` files over 50 MB. It never includes `/srv/agent` (our releases and rendered runtime configs).
- *Encryption.* zstd-compressed, then encrypted with **age** to the instance's archive recipient (`kv-instances/<id>/archive`, a public key). The private identity is in an Ever One-only OpenBao path (§8.4).
- *Upload.* Through **pre-signed multipart URLs** minted by Ever One (`POST /v1/machines/{id}/exports`, §2A.3) and handed to the runtime by Ever Ops' Runtime API, so the VM never holds bucket credentials and Ever Ops never holds the bucket. Object key: `s3://ever-one-archive-<region>/<tenant_id>/<client_id>/<instance_id>/<UTC ts>.tar.zst.age` (a self-hosted installation: its own bucket, §2D), with a `manifest.json` next to it (file count, bytes, sha256 of the ciphertext, git HEAD per repo).

Steps:

| Step | What | Timeout |
|---|---|---|
| E1 | Ever Ops opens the export (`POST /v1/machines/{id}/exports`) and leases the upload URLs to the runtime | 30 s |
| E2 | the runtime exports, with progress heartbeats to Ever Ops | 60 min |
| E3 | Ever Ops calls `:complete`; Ever One **verifies the whole export itself** and trusts nothing the runtime computed: (1) the object exists and its `x-amz-checksum-sha256` matches; (2) Ever One streams the whole object, computes its **own** sha256 of the ciphertext and compares it with the manifest; (3) it **stream-decrypts the whole object** with the instance identity (age), decompresses it and reads it end to end as a tar archive (`tar -t` semantics: every header valid, no truncation, no trailing garbage); (4) the **file count and total bytes** it counted equal the manifest's; (5) it records its own figures (`file_count`, `bytes`, `sha256_ciphertext`, `sha256_tar`) on the `exports` row. Only then → `export.verified`; any mismatch → `export.failed {check}` and every destroy that names this export stays refused (§3.2) | 10 min + 2 min per GB |
| E4 | record the `snapshots` row (Ever Ops) and the `exports` row (Ever One) | 5 s |

**`ExportView`** (`GET /v1/exports/{export_id}`, `GET /v1/instances/{instance_id}/exports`):
`{export_id, instance_id, tenant_id, client_id, machine_id, reason, state: open|uploading|verifying|verified|failed|wiped, created_at, verified_at, manifest {file_count, bytes, sha256_ciphertext, git_heads}, verification {file_count, bytes, sha256_ciphertext, sha256_tar, checked_at, failed_check?}, retention_days, retention_until, grace_until (= retention_until + 7 days), legal_hold, handovers [{handover_id, recipient_kind: customer|caller_held, recipient_fingerprint, created_at, expires_at}], object_key}`.

**`root`**: a provider snapshot of the stopped root disk. It is only for debugging images, and it is kept 7 days.

**`forensic`** (`:snapshot {kind: forensic}`, usually after `:quarantine`): first move the device to `tag:quarantine` through the Tailscale API and keep the VM running, then take a crash-consistent provider snapshot labelled `one.ever.co/role=agent-forensic`. It is kept 90 days or until the post-mortem closes, and only `group:sec-admins` can access it.

Events: `instance.snapshot.created {kind, size_bytes, location}`. Metrics: `co_instance_export_bytes`, `co_instance_export_duration_seconds`.

### 7.7 `instance.upgrade_image`

Input: `{instance_id, target_image_version, window: {start, end, tz}, requested_by, mandatory: false}`. The upgrade is blue/green: the old machine is kept until the new one is healthy.

| Step | What | Timeout |
|---|---|---|
| U1 `await_window` | Ever Ops: wait for the window (the window is engagement data, Ever Ops'). If the instance is `working` when the window opens, wait up to 2 h inside the window; otherwise reschedule for the next window. `mandatory` skips this wait once the deadline has passed. | — |
| U2 `pause` | `instance.pause{reason:maintenance}`, steps S2–S6 | 5 min |
| U3 `safety_export` | `data_export` (kept 7 days) | 60 min |
| U4 `create_new` | Ever Ops calls `:upgrade-image` with a fresh enrollment token; Ever One runs P3–P8 with the target image, without a volume; `doctor` | 8 min |
| U5 `move_volume` | `attach_volume(Move{volume, to:new})` (Hetzner: detach from the old machine, attach to the new one); LUKS open on the new machine | 3 min |
| U6 `verify` | smoke eval, `git status` per repo, memory repo present | 5 min |
| U7 `cutover` | Ever Ops: routes and the Fleet node point at the new machine (instance id unchanged), then `:cutover`; state → the previous state (`ready`, or `paused` if it was paused) | 1 min |
| U8 `retire_old` | 24 h later: `destroy(Machine old, reason: UpgradeOldMachine)` | — |

Rollback after any failure in U4–U6: move the volume back to the old machine, start it, destroy the new machine, and open a needs-a-look item `upgrade_failed`. The default weekly maintenance window is **Saturday 02:00–06:00** in the engagement's time zone (default `Europe/Sofia`, EET); the customer owner can change it in Ever Ops (Q-NEW-P8). Ever One has no notion of windows: it acts when Ever Ops calls.

### 7.8 `instance.destroy`

Input: `{instance_id, mode: archive|destroy_now|wipe_after_retention, requested_by, approval_id, export_for_client: true}`.

**`mode=archive`** (engagement end):

| Step | What |
|---|---|
| D1 `guard` | in prod, requires **two approvals from two different people**: the offboarding request (the client owner's, or the lead operator's / provider admin's) and a second person's confirmation (the lead operator, or for an automated instance the provider's admin; a trial's end record counts as the request, and the trial engagement archives like any other). Ever Ops passes both as `approval_refs` and Ever One refuses a prod archive destroy with fewer than two distinct refs |
| D2 `pause` | steps S2–S5 |
| D3 `final_export` | a `data_export` with the engagement's retention (`retention_days`, 7–180, default 30; trials ≥ 7 days), verified in full (E3). If `export_for_client` is set, Ever Ops calls `:handover`: Ever One decrypts the verified export with the instance identity and **re-encrypts it to the customer's age public key registered in Ever Ops at activation** (`recipient_kind: customer`); a customer without a key gets it re-encrypted to Ever Ops' per-customer key instead (`caller_held`), which Ever Ops decrypts on download behind a 72-hour, audited link in the customer app. Ever One never serves plaintext. |
| D4 `freeze_memory` | Ever Ops: final push, then archive the `<provider>--<customer>-memory` repo (read-only, §8.3) |
| D5 `revoke` | Ever Ops: routes, this instance's connector bindings, git minting, the Fleet node, and deregistration on the inference gateway (IG §3.2, revokes the gateway token); then `:destroy {mode: archive, export_id}`. Ever One: the mTLS cert, the Tailscale device |
| D6 `delete_compute` | Ever One, **only after D3's export is `verified`** (else `423 protected`, nothing deleted): `destroy(Machine)` and `destroy(Volume)` with `export_ref`, so from then on the data exists only as the encrypted export; then the **destroy audit row** `machine_destroy_audit(instance_id, machine_ids, target_id, reason, mode, export_id, manifest_sha256, verified_sha256_ciphertext, verified_at, retention_until, approval_refs, caller, caller_subject, destroyed_at, provider_confirmed_absent)`. Delete forensic/root snapshots past their own retention. |
| D7 `state` | → `archiving` with `retention_until = now + retention_days`; send the confirmation e-mail with the audit summary |

**`mode=wipe_after_retention`** (timer):

| Step | What |
|---|---|
| W1 | Ever Ops: skip if the legal hold is set (`PUT /v1/instances/{id}/legal-hold`); otherwise `POST /v1/instances/{id}:wipe` |
| W2 | Ever One: delete the export objects (all versions) |
| W3 | Ever One: **crypto-shred**: delete `kv-instances/<id>/*`, the archive identity and the `instance-<id>` role from OpenBao (`kv metadata delete` removes every version); for a `sandbox` PVC also the CSI data-encryption key `kv-csi/…/<rbd image id>` (§3.8) |
| W4 | Ever Ops: delete the memory repo, unless the customer asked for a copy (then it was transferred at D3) |
| W5 | verification (§8.5): Ever One signs the machine part and emits `wipe.completed`; Ever Ops adds the memory-repo and diary rows |
| W6 | Ever Ops: state → `destroyed`; wipe report to the customer owner |

**`mode=destroy_now`** is only for machines that never held a client workspace: failed provisioning
(before P10) and eval runners. It runs D5 and D6 without an export (still with the destroy audit row),
then W2–W6 at once. Trials end through `archive` like every other engagement, with their export kept
for the trial engagement's `retention_days` (at least 7 days).

**Retention is enforced by Ever One too.** Every export row carries `retention_until` (from the
`retention_days` it was opened with) and the instance's `legal_hold`. Ever One's daily job
`exports.retention` runs W2, W3 and W5 **on its own** for every instance whose newest export passed
`retention_until` + a **7-day grace** without a wipe, unless a legal hold is set — independent of
Ever Ops' W1 timer — and emits `wipe.completed {initiated_by: retention}` so Ever Ops runs W4 and W6. A
wipe **before** `retention_until` (a customer's early-deletion request) needs, in prod, two
`approval_refs` from two different people, like an archive destroy (§3.2). While `legal_hold` is set,
nothing is wiped by anyone; lifting it restarts the clock at the original `retention_until`.

**Product cattle (A12).** These destroy paths act on product cattle — the servers in Hetzner
target projects, the per-tenant `ever-one-t-*` Kubernetes sandboxes and the VMs in a Proxmox target's
agent pool — and need no per-machine manual approval. Every machine destroy is preceded by a verified
workspace export kept for the client's retention period (or, for `destroy_now`, proves there was no workspace)
and leaves a destroy audit row; Ever One enforces both in code (§3.2), so a caller bug cannot skip them.

Events: `instance.archived`, `instance.destroyed`, `data.wipe.completed {evidence}`. Metric: `co_instance_wipe_duration_seconds`.

### 7.9 Reconciliation (`fleet.reconcile`, every 5 min)

Ever One's job lists, **per target**, every resource with a `one.ever.co/managed-by` label (on Proxmox, the pool; on Kubernetes, the `ever-one-t-*` namespaces) and compares the list with `machines`; the last row is Ever Ops' own check. It also re-runs each target's health checks (`target.degraded` / `target.recovered`, §2A.4) and the daily `:verify` of tenant-owned targets (§2C):

| Finding | Action |
|---|---|
| provider resource with no `machines` row, older than 30 min | **do not delete**; alert `EverOrphanedMachine` and open a needs-a-look item for Ever One staff |
| `machines` row `running`, provider `Missing` | machine → `failed`, event `machine.unhealthy {provider_missing}` then `machine.failed`; Ever Ops sets the instance `failed`; alert |
| provider `Off` but row `running` (unexpected stop) | try `start` once (`machine.unhealthy {provider_off}`), then `failed` |
| tailnet device offline > 5 min while the machine is `running` | `machine.unhealthy {tailnet_offline}` |
| image on the machine ≠ the row | alert `EverInstanceImageDrift`, event `machine.image_drift` |
| labels on the provider resource ≠ the row's tenancy labels | alert `EverMachineLabelDrift` (security); never relabel automatically |
| Kubernetes: a node `NotReady` for 5 min with an agent pod bound to it (lost node) | apply the taint `node.kubernetes.io/out-of-service=nodeshutdown:NoExecute`, force-delete the pod (grace 0) so its `VolumeAttachment` is released, and let the StatefulSet reschedule it with the **same PVC** re-attached on another node; `machine.unhealthy {node_lost}`; the new pod has no identity, so Ever Ops follows with `:rejoin` (IA §3.3). When the node returns, **remove the taint** (otherwise it stays unschedulable for every pod). KubeVirt VMs: the same taint, then the VMI is restarted elsewhere |
| *(Ever Ops)* heartbeat older than 5 min while `ready`/`working`/`waiting` | alert `EverInstanceHeartbeatLost` on Ever Ops' `ever_ops_instance_heartbeat_age_seconds` (the one heartbeat-age series); the meter stops counting (no billing without heartbeats) |

### 7.10 Team fan-out (`POST /v1/batches`)

A **group** of machines is provisioned and reported together; for Ever Ops a group is a **team**
engagement, which provisions all its agent
members together. The caller sends **one** batch; nothing else about provisioning changes: every member
is an ordinary instance with its own machine, keys, tailnet device, volume, budget and lifecycle. Teams
may mix operated and automated agents: `managed` is set per item.

| Item | Rule |
|---|---|
| Request | `POST /v1/batches {group_id, mode, same_target, items: [MachineSpec × n]}`; each item has its own `instance_id` and its own enrollment token. Ever Ops sets `group_id` = the team engagement id and, on each item, `labels.team_engagement` = the same id and `labels.engagement` = the same id (a team purchase is one engagement) |
| Admission | tenant quota, target policy and capacity are checked **for the whole batch** before any backend call (P1 for n machines); with `same_target: true` (default) the policy picks one target that fits all members; if the batch does not fit, `429 quota_exceeded` / `503 capacity_unavailable` / `422 policy_denied` for the batch, no machine created |
| Placement | Hetzner: members share the `pg-<tenant>-<client>` spread group (§3.5), so a team is spread across hosts, and may land in different locations of the same residency set if one location runs out; Kubernetes: one tenant namespace, anti-affinity across nodes, each member in its own isolation mode (§3.8); with `same_target: false` members may land on different targets the policy allows (e.g. an OpenClaw member that needs `vm` on Hetzner while the others run as `sandbox` pods) |
| Concurrency | the batch counts as n jobs against "concurrent provisioning jobs" (§9.2), released as each member finishes; a batch larger than the per-tenant concurrency is created in waves, members in `requested` order |
| Mode `best_effort` (default) | each member succeeds or fails on its own; a failed member is compensated alone (§7.3) and the caller may retry it with a new `instance_id` in a new batch item |
| Mode `all_or_nothing` | if any member ends `failed`, the provisioner destroys the members already created (`reason: ProvisionFailed`) and the batch ends `failed` |
| Readiness | per member: `batch.member_ready {instance_id, machine_id}` when its machine is `ready` (§2A.4); `batch.ready` when all are; `batch.partial` when the batch is final with ≥ 1 ready and ≥ 1 failed (best_effort); `GET /v1/batches/{id}` shows every member's step. Ever Ops shows partial readiness per member and declares the engagement `ready` only when all instances are `ready` and the lead's kickoff brief exists |
| Later lifecycle | pause, resume, upgrade and destroy stay per machine; the caller may send them in parallel for a group. `GET /v1/machines?group_id=` lists the group; cost reports group by `group` or `label:team_engagement` (§9.3) |
| Member replacement | a new member is a new batch of one with the same `group_id`; the old member is destroyed by the normal path |

---

## 8. Storage

### 8.1 Per-instance layout

The directory layout is IA §11.4. This spec decides which disk each part lives on: **`/srv` is the data volume, LUKS2-encrypted** (`aes-xts-plain64`, argon2id) → ext4, mounted `nodev,nosuid`. Client content that IA places outside `/srv` is bind-mounted from it. On gVisor `sandbox` pods the same paths live on the PVC, encrypted by the CSI driver with its per-PVC key instead of in-guest LUKS, and the boot order below is replaced by IA §11.7 (no root steps, no `cryptsetup`).

| Path (IA §11.4) | Disk | Encrypted | In export | Content |
|---|---|---|---|---|
| `/`, `/opt/ever`, `/opt/ever-instance-agent`, `/opt/ever-mcp`, `/etc/ever-instance-agent` | root (image) | provider at-rest only | no | OS, toolchains, runtimes, binaries, config; reproducible |
| `/run/ever-instance-agent/tls` | tmpfs | RAM | no | the instance mTLS key (`ever-agent`, 0600) and certificate; written by the enroll oneshot and lost on reboot by design (IA §3.3; Q-NEW-I7 `:rejoin`) |
| `/run/ever-instance-agent` | tmpfs | RAM | no | sockets, run files, tmux socket |
| `/srv/state/ia/state.sqlite` | data | yes | no | the supervisor's state, link outbox and meter spool. On LUKS because it holds client-derived text (task titles, diary records); the supervisor starts only after the unlock, so nothing needs it before |
| `/srv/state/ia-diary`, `/srv/state/cache`, `/srv/state/tmp` | data | yes | no | diary items and screenshots waiting for upload; caches; `TMPDIR` |
| `/srv/agent/releases`, `/srv/agent/runtime` | data | yes | **no** | our release bundle and rendered runtime configs (our IP) |
| `/srv/workspace/<owner>/<repo>` | data | yes | yes | client repo mirrors |
| `/srv/work/<task_id>` | data | yes | yes | per-task worktrees |
| `/srv/memory` | data | yes | yes | client memory repo checkout |
| `/srv/state/home-agent` → bind-mounted on `/home/agent` | data | yes | yes (minus caches) | runtime state (`~/.claude`, `~/.codex`, `~/.openclaw`) with session transcripts, caches |
| `/srv/state/ia-transcripts`, `/srv/state/ia-recordings` → bind-mounted on `/var/lib/ever-instance-agent/{transcripts,recordings}` | data | yes | transcripts yes, recordings no | supervisor transcripts and session recordings before upload |

Order at boot (IA §2.4 has the units):

1. `ever-agent-enroll.service` (root oneshot) runs only if `/etc/ever-instance-agent/enroll.toml`
   exists: it enrolls (IA §3.2) and writes the identity to `/run/ever-instance-agent/tls`, then deletes
   `enroll.toml`. On a later boot with no identity on tmpfs, the machine waits for `:rejoin` (IA §3.3).
2. `ever-srv-unlock.service` (root oneshot, `ever-instance-agent unlock`) logs in through the secrets
   edge with the instance certificate and reads `kv-instances/<id>/volume`.
3. It runs `cryptsetup open` (first boot: `luksFormat` + `mkfs.ext4`) with the key passed through a
   pipe, zeroizes the key and exits; `srv.mount` (installed by the image, `Requires=`/`After=` the
   unlock unit) mounts `/dev/mapper/srv` on `/srv`, and the bind-mount units follow (IA §2.4).
4. The supervisor (`ever-agent`, `Requires=srv.mount`) starts, logs in for its own leases, installs the
   release and only then accepts tasks.

The unlock step is specified in IA §2.2 (`unlock`) and §2.4 (Q-NEW-P11); the unprivileged supervisor
never holds the volume key.

The volume size comes from the manifest's `machine.disk_gb` (default 80 GB); the root disk is the server type's disk. At 85 % volume usage the instance agent raises an alert. The operator, or automation, runs `resize(Volume)` for +20 GB, and the agent then runs `cryptsetup resize` and `resize2fs` online.

### 8.2 Volume key

The provisioner generates 32 random bytes at P3 and writes them to `kv-instances/<instance_id>/volume` (field `key`), readable only by the instance's own cert-auth role (IA §4.3). The root oneshot `ever-srv-unlock.service` reads it through the secrets edge (bao-edge) with the instance certificate and passes it to `cryptsetup` through a pipe; the unprivileged supervisor never reads it. The key is never written to disk, and it is zeroized after the unlock. A reboot repeats the read. If Ever One (OpenBao behind bao-edge) is unreachable, a rebooted instance cannot unlock its volume (running instances are unaffected); this is accepted (Q-NEW-P2).

`sandbox` pods have no `volume` item: the CSI driver generates the PVC's data-encryption key and keeps it in OpenBao under `kv-csi/` (§3.8), readable only by the CSI driver's role; neither the instance nor Ever Ops ever sees it, and the wipe deletes it (§7.8 W3).

### 8.3 Memory repo mirror (Ever Ops-owned; kept here for the storage picture)

The memory repo, its GitHub App and its schedule belong to **Ever Ops** (the connector gateway mints the token; the org per provider is an Ever Ops setting, Q-NEW-P18). Ever One only supplies the `eu-strict` bundle storage through the export mechanism (§2A.3).

| Item | Value |
|---|---|
| Repo | `ever-ops-memory/<provider>--<customer>-memory` (private): the Ever Ops-controlled GitHub org `ever-ops-memory`, one repo per (provider, customer); a provider may host them in its own org instead |
| Branch | `main`; each instance writes under `instances/<agent-slug>/`, plus shared `client/` files |
| Schedule | nightly at **02:30** in the engagement's time zone; also on pause/suspend/archive, after the kickoff brief, and after any operator edit |
| Credential | Ever Ops' GitHub App "Ever Ops Memory", installed only on `ever-ops-memory` with contents:write on `*-memory` repos; the gateway mints a repo-scoped token per push |
| Residency | clients with `residency = eu-strict` get no GitHub mirror. Their memory is mirrored instead as an age-encrypted `git bundle` to `s3://ever-one-archive-<region>/<tenant>/<client>/memory/` through presigned URLs from `POST /v1/machines/{id}/exports` (Q-NEW-P6). |
| Failure | 2 consecutive failures → needs-a-look |

### 8.4 Snapshot and archive encryption

- **On the VM**, client data at rest is protected by LUKS (§8.1).
- **Provider snapshots** never contain client data in clear. The data is on the volume, and Hetzner snapshots exclude volumes. A Proxmox `qm snapshot` of an instance VM is taken only for `forensic`, and its data disk is still LUKS ciphertext.
- **Exports** are encrypted with age (X25519) to a **per-instance** recipient. The public recipient is at `kv-instances/<instance_id>/archive`. The private identity is at `kv/ever-one/<env>/archive-identities/<instance_id>`, readable only by the provisioner (restore, full verification and customer hand-over through `:handover`, §7.6, §7.8 D3) and never by instances or by Ever Ops. Deleting that identity makes every copy unreadable, including object versions or mirrors we failed to delete. A hand-over copy is re-encrypted to the customer's (or Ever Ops' per-customer) age key under `…/<instance_id>/handover/` and is deleted with the rest by the wipe.
- **Buckets.** `ever-one-archive-<region>` lives on **Hetzner Object Storage** in the same location set as the instance (hosted installation; Kubernetes and tenant-owned targets use the bucket of their residency; a self-hosted installation uses its own S3 bucket or filesystem store, §2D). A Proxmox target that serves residency `homelab` uses its own on-premises S3-compatible store (§8.6). Bucket policy: only the provisioner's role may create pre-signed URLs; objects are prefixed `<tenant_id>/<client_id>/<instance_id>/`, and no caller credential (Ever Ops' included) has bucket access. Versioning is on, and a lifecycle rule deletes non-current versions after 7 days.

### 8.5 Wipe procedure (verifiable)

Steps W2–W5 run this procedure and produce a `WipeReport`: Ever One signs the machine, storage and key checks (`wipe.completed`), Ever Ops adds the memory-repo and row checks, stores it in `audit_events` and e-mails it to the customer owner.

| Check | Evidence recorded |
|---|---|
| The instance's machine(s) are absent | provider `GET` returns 404 for every `machines.provider_id` of the instance (status code + timestamp) |
| Volume(s) absent | 404 for every volume id |
| Provider snapshots absent | `find_by_labels(one.ever.co/instance=<id>)` returns nothing for servers, volumes and images (Kubernetes: VirtualMachines, StatefulSets, PVCs, Secrets, VolumeSnapshots) on the instance's target(s) |
| Export objects absent | after cleanup, `ListObjectVersions` on `<tenant>/<client>/<instance>/` returns 0 versions and 0 delete markers |
| Keys destroyed | OpenBao `kv metadata get` returns 404 for `kv-instances/<id>/volume` (VM guests), `kv-instances/<id>/archive`, `kv/ever-one/<env>/archive-identities/<id>` and, for a `sandbox` PVC, the CSI key `kv-csi/<cluster>/<rbd image id>`, and the Ceph RBD image is absent; the cert-auth role `instance-<id>` and its policy are absent |
| Tailscale device absent | the Tailscale API returns 404 for the device id |
| Memory repo | deleted, or transferred to the client (transfer receipt) |
| Ever Ops rows | `agent_instances` is kept (metadata, no content); the instance's diary content rows are deleted per the retention schedule |

The report lists every check with pass or fail. A failed check keeps the instance in `archiving` and opens a needs-a-look item. A wipe is never reported as a partial success.

### 8.6 Data residency

| Residency code | Compute locations (fallback order) | Object storage | Offered |
|---|---|---|---|
| `eu` (default) | `fsn1`, `nbg1`, `hel1` | Hetzner Object Storage in the same location | yes |
| `eu-de` | `fsn1`, `nbg1` | `fsn1`/`nbg1` | yes |
| `eu-strict` | as `eu-de`, plus no GitHub memory mirror, and LLM providers limited to those with an EU processing commitment | same | on request |
| `us-east` | `ash` | the nearest location with Hetzner Object Storage; EU only with the client's consent | on request |
| `us-west` | `hil` | as above | on request |
| `homelab` | a Proxmox target on the installation's own hardware (e.g. `proxmox-1`) | that target's on-premises S3-compatible store | only for tenants that target admits (§2C `admits`); whether trials or internal agents go there is tenant target policy (§2C) |

The compute locations above are the Hetzner platform targets'. Kubernetes, Proxmox, tenant-owned and
other-cloud targets declare the residency codes they serve (§2C `residency_codes`). Ever Ops passes the customer's residency code in `MachineSpec.residency`; the provisioner rejects any provisioning whose chosen target or location is outside the residency set. Not every server type exists in every location; dedicated CCX types and the US locations have narrower catalogues. `capacity()` therefore checks `GET /datacenters` before creating anything. Residency covers **storage and compute only**; where LLM inference happens is governed by the model providers' terms.

---

## 9. Capacity and cost

### 9.1 Sizing per tier

| Size class | Hetzner type (default) | vCPU / RAM / root disk | Data volume | Used for |
|---|---|---|---|---|
| `Small` | CX22 (shared) | 2 / 4 GB / 40 GB | 40 GB | light work without builds |
| `Standard` | CPX31 (shared AMD) | 4 / 8 GB / 160 GB | 80 GB | most development work (default) |
| `Heavy` | CCX23 (dedicated) | 4 / 16 GB / 160 GB | 120 GB | large repositories and monorepos |
| `XHeavy` | CCX33 (dedicated) | 8 / 32 GB / 240 GB | 200 GB | on request |
| Proxmox `Standard` | — | 4 / 8 GB / 40 GB root + 80 GB data | Ceph RBD | whatever the target policy places on a Proxmox target |
| Kubernetes (every class) | — | the class's vCPU / RAM as requests = limits; root disk from the image (40 GB) | PVC of the class's data-volume size | whatever the target policy places on a Kubernetes target (§3.8) |

Prices come from the provider's API (Hetzner) or from the target's rate card (§2C). A server also pays for its primary IPv4; a hibernated instance costs only its volume. Type names come from the config key `SIZE_MAP` (`Small=cx22, Standard=cpx31, Heavy=ccx23, XHeavy=ccx33`), so a Hetzner catalogue rename is a config change.

Default size per tier: `engineer → Standard`, `senior → Standard`, `lead → Heavy`, `specialist → Small`. The agent manifest's `[machine].size` overrides the default, and an operator may override it per instance (Ever Ops calls `:resize`; audited on both sides).

### 9.2 Quotas and concurrency

Client- and engagement-level limits are **the caller's** (Ever Ops knows customers, engagements and
trials); tenant-level, target and capacity limits are **Ever One's** (enforced on every Provisioner API
call, so one tenant cannot starve another even if a caller has a bug).

| Limit | Default | Enforced by · where |
|---|---|---|
| Instances per client (all non-destroyed states) | 5 (trial: 1) | Ever Ops · P1, R1; staff raise it per engagement |
| Concurrently `working` instances per engagement | as bought on Ever Now (the purchase Ever Ops imports into the engagement) | Ever Ops · the instance agent refuses tasks beyond it |
| Trials per company (verified domain) per provider | 1 (per provider) | Ever Ops · trial grant |
| **Machines per tenant** (all non-deleted machines, any target) | 10, raised per tenant through `TenantQuota` (Q-NEW-P14) | Ever One · `POST /v1/machines`, `/v1/batches`, `:resume`; `429 quota_exceeded {scope: tenant}` |
| **Running machines per tenant** (`running`, not `stopped`/`hibernated`) | 8 (Q-NEW-P14) | Ever One · as above |
| **vCPU per tenant** (sum over running machines, §9.1 sizes) | 40 (Q-NEW-P14) | Ever One · as above |
| **Concurrent provisioning jobs per tenant** | 3 | Ever One · provisioner semaphore (a batch takes n slots in waves, §7.10) |
| **Machines per target** | the target's `limits` (§2C); for example 6 on `proxmox-1` | Ever One · target selection (§2C step 2); `429 quota_exceeded {scope: target}` when a request names a full target |
| **Monthly machine spend per tenant** | soft cap `TenantQuota.max_machine_eur_month` (default none) and the target policy's `cost_ceiling.eur_per_month` (§2C); 80 % → `quota.warning`; 100 % → new machines refused, running ones untouched | Ever One · cost accrual (§9.3) |
| Concurrent provisioning jobs (global) | 5 | Ever One · provisioner semaphore (the Hetzner API rate limit is roughly 3,600 requests/hour per project) |
| Concurrent provisioning jobs per client | 2 | Ever Ops · before calling the API |
| Hetzner servers per project | `PROJECT_SERVER_LIMIT` = 50 (Q-NEW-P9) | Ever One · P1 counts its own resources and alerts at 80 %; the sum of tenant quotas may exceed it (overbooking), so the project limit is checked too |
| Proxmox concurrent agent VMs | `MAX_CONCURRENT_VMS` per target, default 6 (§3.6) | Ever One · P1 |
| Instances per operator | 8; automated instances do not count | Ever Ops · operator assignment |
| Parallel tasks per instance | manifest `max_parallel_tasks` (default 1) | instance agent (Ever Ops policy) |

`TenantQuota` (`GET/PUT /v1/tenants/{tenant_id}/quota`): `{max_machines,
max_running, max_vcpu, max_concurrent_provisioning, max_machine_eur_month, direct_ssh}`. Allowed
backends and residencies are not quota fields: they live in the target policy (§2C). Every change is audited with the caller's staff subject that made it. `GET
/v1/capacity?tenant_id=` returns the remaining quota and the target the policy would choose next to
the capacity report, so Ever Ops can report "can start now" (for automated agents, which start at once)
to Ever Now before a purchase.

### 9.3 Cost tags, cost reports, cost statements (at-cost pass-through) and reconciliation

Every target resource carries the labels in §1. Job `cost.accrue_hourly` (Ever One) fills
`machine_cost_hours` every hour from each target's status and cost model (§2C):

`machine_cost_hours(hour_utc, machine_id, instance_id, caller, tenant_id, client_id, labels jsonb,
managed bool, mode, target_id, backend, location, machine_state running|stopped|hibernated|deleted,
size_name, vcpu, ram_gb, volume_gb, ipv4 bool, compute_eur numeric(12,6), volume_eur numeric(12,6),
ipv4_eur numeric(12,6), traffic_eur numeric(12,6), cost_basis provider_pricing|rate_card|tenant_paid,
price_ref, PRIMARY KEY (hour_utc, machine_id))`.

Export storage is accrued daily per instance into `storage_cost_days(day, instance_id, caller,
tenant_id, client_id, gb_stored, object_storage_eur)`. FX: `fx_rates(day, eur_usd)` holds the ECB
reference rate of each day. Every month, `cost.reconcile_invoice` imports the Hetzner invoice CSV of each
platform project (line items per server and volume, by resource id/name) and stores the difference per
resource; differences become **adjustment rows** on the next statement, never edits of closed hours. A
difference above 5 % for a client opens an Ever One finance needs-a-look item. Inference cost comes from
the inference gateway (IG §3.2 hourly feed and §4.4 usage statement), joined by `instance_id` inside
Ever One.

**`CostReportRow`** — `GET /v1/cost-report` (JSON or CSV; one row per group-by key per period; the
default is per instance per month). Ever One reports **cost only**; it never sees billed hours or
prices:

| Field | Type | Meaning |
|---|---|---|
| `period_start`, `period_end` | timestamptz (UTC) | the reported interval (`period=hour\|day\|month`) |
| `caller`, `tenant_id`, `client_id` | text | tenancy (Ever Ops: `ever-ops`, provider, customer) |
| `group_id` | text \| null | the batch group; for Ever Ops rows the engagement (`labels.engagement`) |
| `labels` | object | the caller labels (Ever Ops: `engagement`, `team_engagement`, `agent`, `tier`) |
| `instance_id`, `machine_ids[]` | text | every machine the instance used in the period (upgrades, hibernate re-creates) |
| `managed` | bool | operated (`true`) or automated (`false`); unchanged cost rules |
| `mode` | text | `production` \| `trial` \| `eval` |
| `target_id`, `backend`, `location` | text | where it ran (the last value; `multi` when it moved in the period) |
| `running_hours`, `stopped_hours`, `hibernated_hours` | numeric(10,2) | hours per machine state |
| `compute_eur` | numeric(12,4) | server / VM / pod cost (running; stopped too where the backend bills it, A5) |
| `volume_eur` | numeric(12,4) | data volume (and the root disk where billed separately) |
| `ipv4_eur` | numeric(12,4) | primary IPv4 |
| `object_storage_eur` | numeric(12,4) | export and memory-bundle storage attributed to the instance |
| `traffic_eur` | numeric(12,4) | billable traffic above the included quota (0 on Hetzner EU in normal use) |
| `machine_eur` | numeric(12,4) | the sum of the five lines above |
| `fx_eur_usd` | numeric(10,6) | the mean ECB rate over the cost hours of the period |
| `machine_usd` | numeric(12,4) | `machine_eur × fx_eur_usd` |
| `inference_usd` | numeric(12,6) | the instance's inference cost from the gateway's statement lines (IG §4.4) |
| `total_usd` | numeric(12,4) | `machine_usd + inference_usd`: **the at-cost pass-through amount** |
| `cost_basis` | text | `provider_pricing` \| `rate_card` \| `tenant_paid` (the tenant pays its own target; amounts 0) \| `mixed` |
| `basis_state` | text | `estimated` (accrued hourly) or `reconciled` (after the invoice import) |
| `adjustment_of` | text \| null | set on adjustment rows: the closed statement they correct |

**`CostStatement`** — `GET /v1/tenants/{tenant_id}/cost-statements?period=YYYY-MM`: one per (caller,
tenant, month), closed on the 3rd day of the next month after invoice reconciliation, signed (Ed25519,
Ever One's statement key): `{statement_id, caller, tenant_id, period, revision, status, rows:
CostReportRow[] (per instance), totals: {machine_usd, inference_usd, total_usd, by_kind, by_client,
by_group, by_mode, by_target}, adjustments[], signature}`; event `cost.statement_closed` (§2A.4).
Corrections after closing are adjustment rows in the next statement.

**Booking rule.** The signed, closed **`CostStatement` is the only Ever One document the caller
books.** The cost report (`GET /v1/cost-report`) is a live estimate for dashboards and reports;
the inference gateway's `UsageStatement` (IG §4.4) is **evidence** behind the statement's
`inference_usd` column (the caller may store it and its signature), never a second booking source.
Ever Ops therefore pulls costs once — on `cost.statement_closed` it fetches the statement and books its
lines — and has no separate inference-usage pull that books money. The payout-statement kinds come from
the `CostReportRow` columns as follows (EUR columns converted with the row's `fx_eur_usd`; the kinds of a
row sum to its `total_usd`, any rounding cent going to `machine`):

| Payout-statement kind | `CostReportRow` columns |
|---|---|
| `machine` | `compute_eur` |
| `storage` | `volume_eur` + `object_storage_eur` |
| `egress` | `ipv4_eur` + `traffic_eur` |
| `inference` | `inference_usd` |

There is no other kind: in particular no `ai_credits` line.

**Pass-through rule.** The statement is **the source of the at-cost usage line on the
provider's payout statement**: Ever Ops deducts exactly `total_usd` per instance (shown per kind of the
table above, per engagement) from what it pays the provider, with no margin for any provider; where a
period's payouts do not cover it, the provider settles the balance with Ever Ops under Ever Ops'
metering rules. Ever One settles the same totals with Ever Ops, recorded on Ever One's ledger
(`crates/ledger`). Neither Ever One nor this statement ever shows a price to a buyer: buyers buy hours on
Ever Now. `mode = trial` and `eval` rows of a tenant's own agents are passed
through too, at cost (Q-NEW-P27: the provider funds its trials and release evals); Ever One's own
e2e and image-build machines carry `caller = ever-one` and are never billed to a tenant.

```sql
-- Ever One: CostReportRow per instance for one month (default grouping; traffic_eur omitted for brevity)
-- ($1 = any date in the month, $2 = tenant_id or NULL for all of the caller's tenants, $3 = caller)
WITH bounds AS (
  SELECT date_trunc('month', $1::date) AS m0, date_trunc('month', $1::date) + interval '1 month' AS m1
), fx AS (
  SELECT AVG(r.eur_usd) AS eur_usd FROM fx_rates r, bounds b WHERE r.day >= b.m0 AND r.day < b.m1
), machine AS (
  SELECT c.tenant_id, c.client_id, c.instance_id,
         (array_agg(c.labels ORDER BY c.hour_utc DESC))[1]          AS labels,
         bool_or(c.managed)                                          AS managed,
         (array_agg(c.mode ORDER BY c.hour_utc DESC))[1]            AS mode,
         CASE WHEN COUNT(DISTINCT c.target_id) > 1 THEN 'multi'
              ELSE MIN(c.target_id) END                              AS target_id,
         array_agg(DISTINCT c.machine_id)                            AS machine_ids,
         COUNT(*) FILTER (WHERE c.machine_state = 'running')         AS running_hours,
         COUNT(*) FILTER (WHERE c.machine_state = 'stopped')         AS stopped_hours,
         COUNT(*) FILTER (WHERE c.machine_state = 'hibernated')      AS hibernated_hours,
         SUM(c.compute_eur) AS compute_eur, SUM(c.volume_eur) AS volume_eur, SUM(c.ipv4_eur) AS ipv4_eur
  FROM machine_cost_hours c, bounds b
  WHERE c.hour_utc >= b.m0 AND c.hour_utc < b.m1 AND c.caller = $3
    AND ($2::text IS NULL OR c.tenant_id = $2)
  GROUP BY 1, 2, 3
), storage AS (
  SELECT s.instance_id, SUM(s.object_storage_eur) AS object_storage_eur
  FROM storage_cost_days s, bounds b WHERE s.day >= b.m0 AND s.day < b.m1
  GROUP BY 1
), tokens AS (
  SELECT u.instance_id, SUM(u.cost_usd) AS inference_usd
  FROM llm_usage_hourly u, bounds b
  WHERE u.hour_utc >= b.m0 AND u.hour_utc < b.m1
  GROUP BY 1
), rows AS (
  SELECT m.*, COALESCE(s.object_storage_eur, 0) AS object_storage_eur,
         m.compute_eur + m.volume_eur + m.ipv4_eur + COALESCE(s.object_storage_eur, 0) AS machine_eur,
         COALESCE(t.inference_usd, 0) AS inference_usd
  FROM machine m
  LEFT JOIN storage s ON s.instance_id = m.instance_id
  LEFT JOIN tokens  t ON t.instance_id = m.instance_id
)
SELECT r.tenant_id, r.client_id, r.labels->>'engagement' AS group_id, r.labels, r.instance_id, r.machine_ids,
       r.managed, r.mode, r.target_id, r.running_hours, r.stopped_hours, r.hibernated_hours,
       ROUND(r.compute_eur, 4) AS compute_eur, ROUND(r.volume_eur, 4) AS volume_eur,
       ROUND(r.ipv4_eur, 4) AS ipv4_eur, ROUND(r.object_storage_eur, 4) AS object_storage_eur,
       ROUND(r.machine_eur, 4) AS machine_eur, fx.eur_usd AS fx_eur_usd,
       ROUND(r.machine_eur * fx.eur_usd, 4) AS machine_usd,
       ROUND(r.inference_usd, 6) AS inference_usd,
       ROUND(r.machine_eur * fx.eur_usd + r.inference_usd, 4) AS total_usd
FROM rows r CROSS JOIN fx
ORDER BY r.tenant_id, machine_eur DESC;
```

`group_by=tenant` sums the rows per tenant (the statement totals); `group_by=label:team_engagement`
(or `group` for a batch) gives a team's machine and inference cost in one line.

**Reports on the caller's side.** Ever Ops imports the cost report hourly (`period=hour`, one
`CostReportRow` per instance and hour) into its own `platform_cost_hours` table, whose columns are the
`CostReportRow` field names, and joins it with its own records of the work. Such a report is an estimate;
it books nothing (the booking is the closed `CostStatement`, above).

---

## 10. Observability

### 10.1 Metrics

**Ever Ops keeps the one metric registry**: `co_` = emitted by Ever One, `ever_ops_` = Ever Ops, `ever_ops_gw_` = Ever Ops'
connector gateway. This section lists **every series the provisioner emits**; the agent runtime's
`co_runtime_*` series are listed in IA §10.1 and the inference gateway's `co_inf_*` series in IG §7.
Shared labels:
`backend` (`k8s` \| `hetzner` \| `proxmox` \| `nodes` \| `<cloud>`), `isolation` (`sandbox` \| `vm`),
`provider_h` (the hashed tenant id, as the registry defines it; never the raw id), `target`, `region`.
Instance, client and engagement ids are never metric labels; per-instance detail is in the events
(§2A.4), the database and the logs. Ever One emits no heartbeat-age series: heartbeat age is measured
once, by Ever Ops (`ever_ops_instance_heartbeat_age_seconds`).

Service side (exported at `/metrics` and scraped in-cluster by vmagent):

| Metric | Type | Labels |
|---|---|---|
| `co_instance_state` | gauge (machines) | `state` (`creating`, `running`, `stopped`, `hibernated`, `deleted`, `quarantined`, `failed`), `backend`, `isolation`, `region`, `size_class`, `provider_h` |
| `co_instance_provision_duration_seconds` | histogram | `backend`, `isolation`, `region`, `result` |
| `co_instance_provision_step_duration_seconds` | histogram | `backend`, `step` |
| `co_instance_provision_failures_total` | counter | `backend`, `step`, `code` |
| `co_instance_job_duration_seconds` | histogram | `job`, `result` |
| `co_instance_job_step_failures_total` | counter | `job`, `step`, `code` |
| `co_instance_pause_duration_seconds` | histogram | `backend` |
| `co_instance_resume_duration_seconds` | histogram | `backend`, `mode` (`power_on`, `recreate`) |
| `co_instance_export_bytes` | histogram | `backend`, `reason` |
| `co_instance_export_duration_seconds` | histogram | `backend`, `reason` |
| `co_export_verifications_total` | counter | `result` (`verified`, `failed`), `check` (on failure) |
| `co_export_retention_overdue` | gauge (instances) | — (past `retention_until` + 7 days, no legal hold, not wiped; must be 0) |
| `co_export_handovers_total` | counter | `recipient_kind` (`customer`, `caller_held`), `result` |
| `co_instance_wipe_duration_seconds` | histogram | `initiated_by` (`caller`, `retention`) |
| `co_destroy_refused_total` | counter | `reason` (`export_not_verified`, `second_approval_required`, `legal_hold`) |
| `co_instance_image_age_days` | gauge | `backend`, `image_version` (age of the oldest image version still pinned) |
| `co_instance_image_drift` | gauge (machines) | `backend`, `reason` (`mismatch`, `unsupported`) |
| `co_backend_api_requests_total` | counter | `backend`, `target`, `method`, `code` |
| `co_backend_capacity_used_ratio` | gauge | `backend`, `target`, `resource` |
| `co_orphaned_resources` | gauge | `backend`, `target`, `kind` |
| `co_instance_cost_eur_hour` | gauge (sum of running machines' hourly cost) | `backend`, `target`, `provider_h` |
| `co_instance_cost_anomalies` | gauge (instances) | `backend`, `provider_h` (machine cost per day > 2× the instance's 7-day median, from `machine_cost_hours`) |
| `co_target_state` | gauge (0/1 per state) | `target`, `backend`, `state` (`active`, `draining`, `disabled`, `degraded`) |
| `co_target_verify_failures_total` | counter | `target`, `check` (incl. the nightly AT-23 isolation probes) |
| `co_policy_denied_total` | counter | `provider_h`, `reason` |
| `co_cost_statement_total_usd` | gauge | `provider_h`, `period`, `basis_state` |
| `co_tenant_quota_used_ratio` | gauge | `provider_h`, `resource` (`machines`, `running`, `vcpu`, `eur_month`) |
| `co_provisioner_api_requests_total` | counter | `caller`, `route`, `code` |
| `co_provisioner_events_undelivered_age_seconds` | gauge | `caller` (oldest §2A.4 push not acknowledged) |
| `co_batch_members` | gauge | `state`, `provider_h` |
| `co_k8s_node_out_of_service` | gauge (nodes) | `target` (nodes carrying the out-of-service taint, §7.9) |

Instance side: vmagent (`tag:monitoring`) scrapes the supervisor's `/metrics` (`:9469`, the `co_runtime_*`
series of IA §10.1) and, on VM guests, node-exporter (`:9100`) over the tailnet; for `sandbox` pods the
volume and memory series come from the agent cluster's kubelet (`kubelet_volume_stats_*`, cAdvisor)
instead of node-exporter (IA §11.7). Tailscale service discovery supplies the targets, and Ever One's
`machines` table supplies the relabeling, so every scraped series carries `backend, isolation,
provider_h, region, image_version, env` plus the scrape target's own identity (one target per machine;
never `client_id`). Ever Ops reads the instance series it needs through the shared VictoriaMetrics with a
`provider_h`-scoped query proxy for provider-facing views. The series this spec relies on are
`node_filesystem_*` (VM guests) or `kubelet_volume_stats_*` (`sandbox`) for `/srv`, and the supervisor's
`co_runtime_egress_denied_total` (IA §10.1, §10.5 `egress.denied`).

### 10.2 Logs

Vector ships the following to Loki over `tag:platform:3100` (IA §2.5):

- journald for `ever-instance-agent`, `ever-egress`, `unbound`, `tailscaled` and `auditd`;
- the kernel log, including nftables drop logs (rate-limited);
- supervisor **metadata** events (never prompts, never chat bodies).

Labels: `env, instance_id, tenant, agent_slug, backend, isolation, region, unit` (the client id stays in the log body). On `sandbox` pods there is no journald or kernel log: the supervisor's JSON log on stdout is collected by the agent cluster's log agent with the same labels. Loki is Ever One's; Ever Ops' console reads an instance's logs through a query proxy that enforces the operator's provider. High-cardinality ids (task id, run id) stay in the log body. The supervisor redacts before writing (IA §2.5), and a Vector `remap` transform applies the shared secret patterns again. Loki retention: 30 days for instance logs, 400 days for `unit=auditd` (security events).

**Errors.** The provisioner reports its own errors to a self-hosted **GlitchTip**, project
`ever-one-provisioner` (the Rust `sentry` crate pointed at GlitchTip's DSN; the DSN is optional for
self-hosters, §2D). Instances do not reach GlitchTip (they reach only the tailnet services of §6.2); their
failures arrive as runtime alerts and logs (IA §2.5, §10.5).

### 10.3 Alerts

The rules are vmalert rules kept in the installation's GitOps repository, Ever One's and Ever Ops' apart. Every rule carries the label `notify="email"`, or Alertmanager will not route it.

| Alert | Expression (sketch) | For | Severity |
|---|---|---|---|
| `EverInstanceProvisionFailed` | `increase(co_instance_provision_failures_total[10m]) > 0` | 0m | page (business hours) |
| `EverInstanceProvisionSlow` | `histogram_quantile(0.95, sum by (le, backend, isolation) (rate(co_instance_provision_duration_seconds_bucket[1h]))) > 360` | 15m | warn |
| `EverInstanceHeartbeatLost` (Ever Ops' rule) | `ever_ops_instance_heartbeat_age_seconds{state=~"ready\|working\|waiting"} > 300` | 0m | page |
| `EverInstanceDiskHigh` | VM guests: `1 - node_filesystem_avail_bytes{mountpoint=~"/srv\|/"} / node_filesystem_size_bytes > 0.85`; `sandbox`: `1 - kubelet_volume_stats_available_bytes / kubelet_volume_stats_capacity_bytes > 0.85` for `agv-*` PVCs | 10m | warn |
| `EverInstanceImageDrift` | `co_instance_image_age_days > 90 or co_instance_image_drift > 0` | 1h | warn |
| `EverExportVerificationFailed` | `increase(co_export_verifications_total{result="failed"}[1h]) > 0` | 0m | warn (the destroy it guards stays blocked) |
| `EverExportRetentionOverdue` | `co_export_retention_overdue > 0` | 1h | page (retention is a promise to the customer) |
| `EverIsolationProbeFailed` | `increase(co_target_verify_failures_total{check=~"isolation.*"}[1d]) > 0` | 0m | page (security) |
| `EverNodeOutOfService` | `co_k8s_node_out_of_service > 0` | 30m | warn (remove the taint once the node is back, §7.9) |
| `EverInstanceStuckState` | instance in `provisioning`/`enrolling` > 15 min, or an `archiving` export > 2 h (gauge from Ever Ops' worker; Ever One's side is the 10-minute `machine.ready` limit, §7.3) | 0m | page |
| `EverOrphanedMachine` | `co_orphaned_resources > 0` | 30m | warn |
| `EverProviderCapacityHigh` | `co_backend_capacity_used_ratio > 0.8` | 1h | warn |
| `EverEgressDenialsSpike` | `increase(co_runtime_egress_denied_total[5m]) > 20` for one scrape target (same threshold as IA `egress.denied`) | 0m | warn (security) |
| `EverInstanceCostAnomaly` | `co_instance_cost_anomalies > 0` | 2h | warn |
| `EverProviderQuotaHigh` | `co_tenant_quota_used_ratio > 0.8` | 1h | warn (also event `quota.warning`) |
| `EverMachineLabelDrift` | §7.9 label mismatch | 0m | warn (security) |
| `EverProvisionerEventsLag` | `co_provisioner_events_undelivered_age_seconds > 300` | 5m | page (Ever Ops is blind without events) |
| `EverTargetDegraded` | `co_target_state{state="degraded"} == 1` | 15m | warn (page if it is a tenant's only allowed target) |
| `EverCostStatementNotClosed` | a tenant's statement for the previous month still `open` on the 4th | 0m | warn (finance) |

---

## 11. Operator path (`ever-one provision`)

Operators create, inspect and destroy machines with the operator CLI `ever-one provision`
(`crates/server/src/provision.rs`, spec 015 decision 24). It is a client of the Provisioner API that
authenticates as a registered caller with a client certificate (§2A.1), so quotas, target policy,
idempotency, audit and the export gate apply to operators exactly as to any other caller. What it creates
carries the labels of §1 (`one.ever.co/tenant` = the tenant's id), and it prints JSON in the shape of
`MachineView` (§2A.3).

### 11.1 Create

`provision create` takes the tenant, the client, the agent and the tier, and optionally the backend,
target, size, residency, mode (`production`, `trial`, `eval`), `--automated` (an automated agent: no
operator, `managed = false`), the team engagement, the image version and the disk size; spec 015
decision 24 lists the flags. The enrollment token is never a flag and never printed: the CLI reads one
the controller minted from a file, or mints a new one into a new owner-only file and prints only its
SHA-256.

| Output | Where |
|---|---|
| JSON on stdout: the machine's `MachineView` (§2A.3) | captured by the operator |
| Exit codes: `0` done (the machine runs), `2` refused (validation, policy, quota, protection: any `4xx`), `3` a backend or server error (`machine.failed`, any `5xx`, the listener unreachable), `4` a timeout | |

The machine side of a create (Tailscale join, LUKS unlock, release install, `ever-instance-agent doctor`,
the smoke eval) is the runtime's, through enrollment with its controller (§5.4, IA §3.3); the CLI does
not reproduce it and never puts a Tailscale key in user-data (§5.2).

### 11.2 Destroy

`provision destroy <machine> --mode archive|destroy-now --reason … --approval <ref>…` asks for
confirmation unless `--yes` is given and refuses to run without at least one `--approval` (the client's
offboarding request; for a trial, the trial-end note). The server's export gate decides (§3.2, §7.8):
`archive` deletes compute only after the export is verified as §7.6 E3 says, and `destroy-now` is
accepted only for a machine that never held a client workspace. After the retention date (the
engagement's `retention_days`, 7–180, default 30) the wipe runs as §7.8 W1–W6 say; `exports.retention`
runs W2, W3 and W5 on its own when no caller has wiped within the grace period (§7.8).

---

## 12. Acceptance tests

The automated end-to-end suite is `crates/plugins/provisioner/tests/e2e_lifecycle.rs` in `ever-co/one` (feature `e2e`). It drives the **Provisioner API** with a scripted caller (the `fake_caller` module of `crates/test-utils`, Ever Ops-shaped: mints enrollment tokens, serves a minimal Runtime API enroll/link from `instance-proto`, consumes events) and, nightly, a staging Ever Ops. It runs nightly against a staging Hetzner project, a Proxmox pool and staging namespaces of the dedicated agent cluster (gVisor `sandbox` pods; `vm` only where a target offers KubeVirt, otherwise the `vm` branch asserts the fallback of §2C step 2), using a test agent `test-echo@0.1.0` whose smoke eval needs ≤ 5 k tokens, once per runtime. Every test records its timings as metrics.

| # | Scenario | Assertions |
|---|---|---|
| AT-01 | **provision** (Hetzner, `eu`) | `ready` ≤ 6 min p95 over the last 10 runs, hard limit 20 min; the server has every §1 label, delete-protection on, and firewall `ever-agent-default` attached; an external `nmap -Pn` on the public IPv4 shows every port filtered; a `provider_ops` row exists for every step |
| AT-02 | **enroll** | a second enroll call with the same token and a call with an expired token get `401 enrollment_refused {reason: token_invalid}`; a wrong server binding and a call from another IP (Hetzner) get `{reason: binding_mismatch}`; a wrong image version `{reason: image_mismatch}` (IA §3.3); `enroll.toml` is deleted; the Tailscale device carries only `tag:agent-instance` and the tenant tag; the cert's URI SAN is `spiffe://one.ever.co/instance/<id>` with a TTL ≤ 7 days |
| AT-03 | **smoke eval** | the eval passes; the inference gateway attributes the usage to the instance; no child process environment holds a real provider key (`ANTHROPIC_API_KEY=ever-local`, IA §11.5) |
| AT-04 | **egress** | as `agent`: `getent hosts example.com` returns nothing (NXDOMAIN); `curl https://1.1.1.1` blocked (nftables); `registry.npmjs.org` allowed; `api.anthropic.com` blocked; metadata `169.254.169.254` blocked; from the outside, the Hetzner firewall blocks TCP 22 and 25 outbound (test from a root shell: `nc -vz smtp.gmail.com 25` times out) |
| AT-05 | **isolation** | from instance A, TCP to instance B's tailnet IP on 22, 9469 and 80 times out; the Tailscale ACL `tests` pass in CI |
| AT-06 | **pause** | `instance.pause` takes ≤ 3 min; the meter has a final `paused` event; the memory repo was pushed (new commit sha); server status `off`; state `paused` |
| AT-07 | **resume (stopped)** | ≤ 2 min to `ready`; workspace files and git HEADs are identical to before the pause (checksums from the instance agent) |
| AT-08 | **hibernate + resume** | `:hibernate` without a verified export → `423 protected`, the server untouched; force `hibernate` through H0–H1: a verified export exists first, a destroy audit row is written, the server returns 404 and the volume is present and detached. Resume re-creates the machine in ≤ 6 min with the same instance id and a new machine id; LUKS opens; data identical; the old Tailscale device is removed and the new one is tagged |
| AT-09 | **operator session** | Tailscale SSH as `operator` from an operator of a provider with direct SSH (`group:ops-p-<short10>`) passes the `check` and leaves a recording in `tsrecorder`; the same user cannot reach a machine of another provider; Ever Ops' `tag:session-broker` can; `ever-instance-agent attach --mode view` works (IA §12); SSH as `ever-ops` from a non-`group:sec-admins` device fails; SSH while the recorder is down is refused |
| AT-10 | **Proxmox isolation** | from a trial VM on `evagnt0`, a host on the cluster's LAN and any address on its management networks (RFC 1918 ranges) time out; the internet allowlist works; the token cannot read a VM outside the pool (`GET /nodes/<node>/qemu/<vmid outside the pool>/config` → 403) |
| AT-11 | **snapshot (data_export)** | the object exists at the expected key; `x-amz-checksum-sha256` matches; Ever One's own figures (`file_count`, `bytes`, `sha256_ciphertext`) on `GET /v1/exports/{id}` equal the manifest; decrypting with the instance identity gives back the workspace; the tar contains no `node_modules` and nothing under `/srv/agent`. Negative: an export truncated in its last chunk, one with a manifest that under-counts files, and one whose middle chunk is corrupted each end `export.failed` (a first-chunk check alone would pass them) |
| AT-12 | **upgrade_image** | image N → N+1 inside a test window: data identical; old machine kept 24 h, then destroyed. A forced failure in U6 rolls back to the old machine with the data intact |
| AT-13 | **destroy (archive) + wipe** | `:destroy {mode: archive}` without a verified export (none, or one whose E3 check failed) → `423 protected`, nothing deleted; in prod mode with one `approval_ref` → `423 {reason: second_approval_required}`; `destroy_now` on a machine that reached P10 → refused. After a proper `archive`, the server and volume return 404, the export is present with `retention_until` = now + the engagement's `retention_days`, and a `machine_destroy_audit` row names it. After a forced retention expiry, `wipe` passes every §8.5 check: the OpenBao paths return 404 and `ListObjectVersions` is empty. The signed `WipeReport` is attached to the audit trail |
| AT-14 | **idempotency** | kill the provisioner between P4's API call and its DB update, then restart it: exactly one server exists with the idem label, and the job completes |
| AT-15 | **compensation** | inject a smoke-eval failure: machine and volume destroyed, Tailscale device and token revoked, state `failed`, needs-a-look created, and `fleet.reconcile` reports no orphan |
| AT-16 | **quotas** | a 6th instance for a client with quota 5 → Ever Ops' P1 rejects it with `quota_exceeded`, and no Provisioner API call is made; a tenant at `max_machines` → `POST /v1/machines` returns `429 quota_exceeded {scope: tenant}` and no backend call is made; another tenant is unaffected; a full target → the next candidate target, or `429 {scope: target}` when the request named it |
| AT-17 | **residency** | client `eu-de` with `fsn1` capacity simulated as unavailable → falls back to `nbg1`, never `hel1`; a `us-east` request from a client without US approval → rejected |
| AT-18 | **alerts** | stop the instance agent → `EverInstanceHeartbeatLost` fires within 6 min and reaches the e-mail receiver (label `notify="email"`); fill `/srv` to 86 % → `EverInstanceDiskHigh` fires |
| AT-19 | **Provisioner API contract** | the OpenAPI document validates; every §2A.3 route rejects a caller without the Ever Ops client cert and a request from an instance's tailnet IP; same `Idempotency-Key` + same body → same `pjob_id`; same key + different body → `409 idempotency_mismatch`; `enrollment.token` never appears in logs, DB rows or `GET` responses (grep + DB scan) |
| AT-20 | **events** | every lifecycle step emits its §2A.4 event exactly once per `id` (duplicates allowed, ids equal); killing the push consumer for 10 min loses nothing (`GET /v1/events?after=` recovers); `EverProvisionerEventsLag` fires |
| AT-21 | **team batch** | `POST /v1/batches` with 4 members (`best_effort`): 4 machines with the same `one.ever.co/l-team-engagement`, one spread group, `batch.member_ready` × 4 then `batch.ready`; with one member's smoke eval forced to fail → `batch.partial`, the failed member compensated alone; in `all_or_nothing` the 3 others are destroyed; a batch larger than the provider's free quota → rejected before any backend call |
| AT-22 | **tenancy labels** | a request without `tenant_id` → 422; a caller naming another caller's tenant → 404; relabeling a resource by hand → `EverMachineLabelDrift`; `GET /v1/cost-report?group_by=tenant` sums equal the per-instance rows and the closed `CostStatement` totals; `total_usd` = `machine_usd + inference_usd` and `inference_usd` equals the gateway's statement for each instance |
| AT-23 | **Kubernetes target** (nightly on the dedicated agent cluster; per PR the API-level part against kind, §3.8) | `sandbox` (default) and, where offered, `vm` modes: provision → `ready` (p95 ≤ 5 min `sandbox`, ≤ 8 min `vm`); the `sandbox` pod has `runtimeClassName: gvisor` in the tenant's namespace, is admitted under Pod Security `restricted` with no root process (IA §11.7), runs under its ResourceQuota and egress policy, with its own PVC from the encrypted class; every §3.8 probe passes (cluster DNS, API server, other namespaces, node IPs, metadata and another tenant's instance unreachable; a non-allowlisted name does not resolve; `/srv` on the encrypted class or a `crypt` device; gVisor or VM guest kernel ≠ node kernel); the provisioner's service account is refused outside `ever-one-t-*`; pause/resume, hibernate (= stop: PVC kept, no export needed), destroy (PVC deleted only after the verified export) + wipe pass the §8.5 checks (the PVC's CSI key returns 404); **lost node**: a worker powered off → out-of-service taint, pod force-deleted, rescheduled with the same PVC, `:rejoin` re-enrolls it, data intact, taint removed when the node returns; `:quarantine` and `:revoke` change the instance's network policy (§3.1); a policy with `k8s_isolation: vm` or a request with `machine.isolation: "vm"` (an OpenClaw/OpenHands release) lands on KubeVirt, or on Hetzner/Proxmox when the cluster has no KubeVirt, or gets `422 policy_denied {isolation}` when the policy allows neither |
| AT-24 | **target policy** | tenant policy `allowed_backends: [hetzner]` + `backend: proxmox` → `422 policy_denied {backend_not_allowed}`; a client policy narrows residency to `eu-de` → only `fsn1`/`nbg1`; `mode_overrides.trial` sends a tenant's trials to a Proxmox target that admits it, and to Hetzner for a tenant that target does not admit; `cost_ceiling` refuses a Heavy size; a resume after hibernation stays on the same target; a policy listing `nodes` is refused |
| AT-25 | **tenant-owned target** | registering a Hetzner project and a Kubernetes cluster with minimal credentials: `:verify` passes; a cluster-admin kubeconfig is refused; credentials never appear in any `GET`, log or event; machines on it report `cost_basis: tenant_paid` with zero amounts; `:disable` is refused while machines exist |
| AT-26 | **self-hosted** | Ever One's compose profile with `secrets-ever`, the operator's Hetzner token and Tailscale tailnet, filesystem archive store: provision → `ready`, the secrets edge serves the five paths, LUKS unlock works, export + wipe pass §8.5 (keys absent in `secrets-ever`), no request reaches Ever's hosted services |
| AT-27 | **runtimes** | the same instance lifecycle (AT-01, AT-03, AT-06, AT-07) passes for releases pinned to each of `claude-code` (cli and sdk), `codex`, `openclaw` and `openhands` on Hetzner and on a Kubernetes target (`sandbox` for `claude-code` and `codex`; `openclaw` and `openhands` request `vm` and land on Hetzner/Proxmox when the agent cluster offers no KubeVirt); usage at the gateway carries the right `runtime` |
| AT-28 | **exports, hand-over, retention** | `GET /v1/exports/{id}` and `GET /v1/instances/{id}/exports` return every export with Ever One's verification figures; `:handover {recipient_kind: customer}` produces an object that decrypts with the customer's age key and not with the instance identity, and no plaintext object ever exists; `caller_held` produces one Ever Ops can decrypt; with a forced clock, an archived instance whose caller never calls `:wipe` is wiped by Ever One at `retention_until` + 7 days (`wipe.completed {initiated_by: retention}`); with `legal_hold` set, neither path wipes and `:wipe` answers `423 {reason: legal_hold}`; an early `:wipe` in prod with one `approval_ref` → `423 {reason: second_approval_required}` |
| AT-29 | **backend trait** | for each backend: `isolate_network` (`Allowlisted` → `Quarantine` → `DenyAll` → `Allowlisted`) changes reachability as the §3.1 table says; `deliver_enrollment` lets a machine without identity re-enroll; `price` equals the target's cost model; `verify` reports every §2C probe and fails on a too-broad credential; every `ProvisionError` maps to the §3.4 HTTP row |

Release gate: AT-01 to AT-11, AT-13 to AT-16 and AT-19 to AT-22, AT-24, AT-27, AT-28 and AT-29 must be green in stage before any change to `provisioner*` or the Provisioner API merges to `main` in `ever-co/one`; a change to `provisioner-k8s` also needs AT-23, a change to tenant targets AT-25, and a release of Ever One's compose profile AT-26. A Provisioner API change also needs every caller's contract tests (Ever Ops' first) green against the new OpenAPI document.

---

## 13. Settled choices (Q-NEW-P*)

| # | Topic | Choice |
|---|---|---|
| **Q-NEW-P1** | Hibernation of paused Hetzner machines (Hetzner bills stopped servers in full) | A `hibernated` sub-state after 72 h paused or 24 h suspended: the server is deleted only after a verified workspace export (A12, §7.4 H0) and the encrypted volume is kept. Resuming from hibernation takes ≤ 6 min instead of ≤ 2 min; a paused instance then costs only its volume. |
| **Q-NEW-P2** | Encryption of the data volume `/srv` | LUKS with a per-instance key read from OpenBao at boot. A rebooted instance cannot unlock while Ever One's secrets edge or its uplink is down; running instances are unaffected. Without the key, data at rest on a provider disk would be protected only by the provider and the wipe could not be proven; with it, crypto-shredding at offboarding is possible. |
| **Q-NEW-P3** | Product machines and export before destroy | Agent machines are product cattle, outside the installation's no-delete rule for infrastructure and without a manual approval per change: the servers in the Hetzner target projects, the VMs in a Proxmox target's agent pool (VMID 7000–7999) and the `ever-one-t-*` namespaces of the dedicated agent Kubernetes cluster, operated by the provisioner's restricted tokens. The provisioner may destroy them at engagement end or after 72 h hibernation **only after a verified workspace export** to object storage kept for the client's retention period (7–180 days), with the audit record. Infrastructure other than agent machines keeps the installation's change process; tenant-owned and self-hosted targets follow their owners' rules. Automation cannot ask for a manual approval per VM, and without this rule the product could not offboard clients or clean up failed provisions. Applied in A12, §7.4 H0–H1, §7.8 and §11. |
| **Q-NEW-P4** | Network isolation of Proxmox agent VMs | The Proxmox SDN simple zone `evagent` / VNet `evagnt0` (`10.77.0.0/22`, SNAT, DHCP), with a firewall group that drops every private, link-local and CGNAT destination. On a cluster that also runs other production workloads it is a host change, made under the installation's change process. Trial VMs run untrusted client code; without it they could reach the cluster's LAN. |
| **Q-NEW-P5** | Auto-pause after no task activity | After **8 h** in `ready`/`waiting`; clients can opt out. It saves machine cost and removes attack surface while nobody uses the instance. |
| **Q-NEW-P6** | Memory mirror for clients with strict EU residency | GitHub by default (client code is already on GitHub); `eu-strict` clients get only the encrypted bundle in EU object storage, which keeps residency claims honest. |
| **Q-NEW-P8** | Default weekly maintenance window | Saturday 02:00–06:00 in the engagement's time zone (default EET), editable by the client, so image upgrades and reboots do not interrupt working hours. |
| **Q-NEW-P9** | Hetzner project server limit and per-client instance quotas | 50 servers per project (`PROJECT_SERVER_LIMIT`; new Hetzner projects can start with a lower limit, and above it provisioning fails with `QuotaExceeded`); 5 instances per client, 1 per trial. |
| **Q-NEW-P10** | Runtime adoption lag and pinned runtimes | Both: a runtime release is adopted ≥ 7 days after it is public, and a pinned runtime set is baked into the image, with no runtime auto-update on instances; security fixes bypass the lag. Weekly releases (OpenClaw) and harnesses distributed through npm are a supply-chain path into every instance. |
| **Q-NEW-P11** | What this spec fixes for `instance-agent-spec.md` | IA carries all four: (a) the supervisor opens the LUKS `/srv` before installing the release, and bind-mounts `/home/agent` and the transcript/recording dirs from it (§8.1); (b) two lease items, `volume` and `archive`, in `kv-instances/<id>/` (§8.2, §8.4); (c) the Tailscale policy of §6.2 is the ACL that IA §11.1 summarises (tags `tag:platform`, `tag:gateway`, `tag:inference-gateway`, `tag:monitoring`; recorder enforced; break-glass user `ever-ops`); (d) on Hetzner, the enrollment also checks the source IPv4. The two specs give an implementer one answer. |
| **Q-NEW-P12** | Names of the deployables | **`ever-one-*`**: namespaces `ever-one-*`, deployables `ever-one-provisioner` / `ever-one-inference-gateway`, secrets `kv/ever-one/*`, buckets `ever-one-archive-*`, label prefix `one.ever.co/`, metrics `co_*`. Code in `ever-co/one` (`crates/plugins/provisioner*`, `agent-runtime`, `inference-gateway`). Every manifest, secret path and dashboard carries the name. |
| **Q-NEW-P14** | Per-tenant quotas on Ever One (§9.2) for a new tenant (an Ever Ops provider) | 10 machines / 8 running / 40 vCPU / 3 concurrent provisions until the caller's staff raise them; an optional monthly machine-spend cap. These defaults apply from a tenant's first request, so one tenant's growth (or a caller bug) cannot exhaust a shared platform target for the others. |
| **Q-NEW-P15** | Provider (tenant) isolation depth and direct Tailscale SSH | One shared Hetzner project per environment by default, with labels, spread groups, per-provider tailnet tags and quotas; a dedicated project only for a provider that contracts for it. Direct Tailscale SSH for `group:sec-admins` and for the operators of providers whose `providers.toml` entry says `direct_ssh = true` (default `false`); every other provider's operators connect only through Ever Ops' session broker. Per-provider projects multiply tokens, limits and invoices; direct SSH for more operators widens the blast radius of a mis-scoped ACL. |
| **Q-NEW-P17** | Workloads on **Ever Nodes** (§3.7) and what a Node must prove | Only trial and customer-flagged non-sensitive instances, of providers that opt in, until an audit of the Nodes stack passes; Nodes attest (TPM measured boot or SEV-SNP/TDX) and run a microVM per instance with the LUKS key released only to the attested guest. `backend: auto` never picks Nodes before the audit: user-contributed hardware is untrusted by default, and customer code and memory must not be readable by the Node owner. |
| **Q-NEW-P18** | Where customer memory repos live (§8.3) | In the Ever Ops-controlled GitHub org `ever-ops-memory`, one private repo per (provider, customer) named `<provider>--<customer>-memory`, GitHub App "Ever Ops Memory" (§8.3); a provider may host them in its own org; the `eu-strict` bundle stays in Ever One's archive bucket under `<provider>/<customer>/memory/`. One agency's org never hosts another agency's customer memory. |
| **Q-NEW-P19** | The Provisioner API's routes | §2A.3 is the contract. The README §2 list is the minimum; this spec adds identity issuance (`:issue-identity`, `:renew-identity`, `:rotate-identity`, `:revoke`), exports (`/exports`, `:complete`, `:handover`), `:quarantine`, `:cutover`, `:resize`, `:rejoin`, `:wipe`, `/batches`, provider quotas, `/images` and `/runtime-releases`, and README §2 refers to §2A.3 for the full list. Identity issuance stays in Ever One because the Instance CA, the tailnet and OpenBao are Ever One's, while the public enroll endpoint stays Ever Ops' (README §2); without these routes Ever Ops would need OpenBao, Tailscale or bucket credentials, breaking the boundary of README §3. |
| **Q-NEW-P20** | Default mode of a team batch (§7.10) | **`best_effort`** (members ready independently), with per-member readiness shown to the customer; Ever Ops may request `all_or_nothing` for small teams. A team of four does not lose three ready machines because one hit a capacity error. |
| **Q-NEW-P21** | Kubernetes isolation: which modes run which workloads | **Per-tenant policy. Default: a gVisor-sandboxed pod per instance (`runtimeClassName: gvisor`) for every workload**, in a per-tenant namespace with a ResourceQuota, a NetworkPolicy egress allowlist and a PVC per instance with export-before-destroy; **a KubeVirt VM per instance only when the tenant's target policy asks for VM isolation** (`k8s_isolation: vm`), or those tenants are placed on Hetzner / Proxmox. Releases that need rootless Docker (OpenClaw, OpenHands) request `vm` themselves (§3.8). Kata is not a supported mode. gVisor replaces kernel-level controls (nftables, LUKS, TUN, systemd) with user-space and storage-layer ones (§3.8 substitutions). |
| **Q-NEW-P22** | The hosted platform's Kubernetes agent target | **The dedicated agent cluster** (§3.8): VMs reserved for it, containerd + `runsc` with the `gvisor` `RuntimeClass`, Cilium, ceph-csi RBD with its Vault KMS (one key per PVC in OpenBao), no shared workloads, KubeVirt optional. **Never a cluster that runs the installation's own services** and never a cluster shared with CI runners: untrusted agent code next to production services, or next to CI secrets, is the risk this avoids. An installation without such a cluster offers no Kubernetes platform target; tenants may still register their own clusters. |
| **Q-NEW-P23** | Moving an instance between targets (a target draining, a policy change, a tenant leaving a target) | **Same backend, same residency: automatic on resume after hibernation (§2C step 6). Across backends: an explicit caller request that runs `data_export` → new machine on the new target → restore → destroy the old (approval as for an upgrade).** Never automatic on a running instance: a move rebuilds the machine, so it is visible and approved. |
| **Q-NEW-P24** | Who registers **tenant-owned targets**, and how they are billed | **The tenant's admins through the caller (Ever Ops provider portal); credentials write-only, verified before use and daily; cost basis `tenant_paid` (zero on the statement; the tenant pays its cloud directly).** Tenants run on their own Kubernetes, Hetzner or Proxmox capacity, and the platform still guarantees isolation. |
| **Q-NEW-P25** | Tailnet for self-hosted installations | **The operator's own Tailscale tailnet; Headscale only once it passes the §6.2 ACL tests, `check` SSH and session recording.** The ACL tests and recorded SSH are security controls, not conveniences. |
| **Q-NEW-P26** | Small self-hosts without OpenBao | **Ever One's built-in `secrets-ever` backend (envelope encryption in Postgres, key ring from `ONE_SEAL_KEYS`) plus a built-in Instance CA, for single-installation self-hosts**, served through the same secrets-edge paths; documented as weaker (no HSM or Raft, key ring on the host); hosted Ever One always uses OpenBao. Self-hosting does not require running OpenBao for a three-agent agency. |
| **Q-NEW-P27** | `trial` and `eval` machine costs | **Passed through to the tenant at cost, like production:** Ever One usage is always passed through at cost to the provider, deducted on its payout statement; the provider funds its own trials and release evals, which are its acquisition cost. Ever One's own CI/e2e machines are never billed to tenants. |
