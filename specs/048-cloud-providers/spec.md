# Spec H27: Cloud providers — servers created through provider APIs become nodes

**Parents:** [H03](../024-compute-targets/spec.md) (a server is a `node` target), [H04](../025-node-agent/spec.md)
(enrollment, SSH bootstrap, install paths), [H02](../023-durable-programs/spec.md) (programs),
[target architecture](../hosting/01-target-architecture.md) §5.1, §13 (Ever-managed capacity).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **`cloud` contract v2**: catalogues, idempotent create with labels, adoption, power, resize, rebuild, firewalls, private networks, placement groups, provider SSH keys, floating IPs, load balancers, prices, quotas, bare-metal rescue and reinstall | `crates/contracts/cloud` (additive; existing methods unchanged) |
| **Cloud accounts**: several per provider per workspace, BYO or Ever-managed, typed sealed credentials | `p_compute.cloud_accounts` (backfilled from `p_compute.clouds`, which stays) |
| **Server lifecycle as programs**: provision, adopt, reinstall, destroy, reconcile | `compute` plugin programs `servers.provision`, `servers.reinstall`, `servers.destroy`, `cloud.reconcile` |
| **Catalogue cache and cost estimates** | `p_compute.cloud_catalog`; `p_compute.servers.price` |
| **Provider plugins**: Hetzner Cloud, Hetzner dedicated, DigitalOcean, Vultr, Linode/Akamai, Scaleway, OVHcloud, UpCloud, AWS EC2, Google Compute Engine, Azure, Leaseweb, Proxmox VE, fake | decision 29 |
| **Fakes and conformance**: `cloud-fake`, HTTP doubles per provider, one scenario suite | `crates/plugins/cloud-fake`, `crates/provisioner-mocks` (extended), new `crates/cloud-conformance` |
| **Console**: connect an account; create-server wizard with live prices; account and server provider panels | `packages/plugins/compute` |

## 2. User scenarios

1. **A server on the user's Hetzner project (P1).** A workspace connects a Hetzner Cloud token, picks Falkenstein,
   `cpx31` (price shown), Debian 12, pool `fra`; One creates the firewall, network and placement group, then the server
   with cloud-init; the agent enrolls; the node joins the pool. *Test:* `cloud-fake` end to end; live tier on Hetzner.
2. **An Ever-managed server (P1).** A paid workspace picks "Ever-managed", size `standard-4`; One creates it in Ever's
   account; the console shows the machine time at cost; the workspace never sees a provider credential. *Test:*
   platform credentials on `cloud-fake`; billing event carries the provider price, rate 1.
3. **Five providers (P1).** The same wizard creates servers on Hetzner Cloud, DigitalOcean, Vultr, Linode and
   Scaleway; each enrolls. *Test:* an end-to-end run in the live tier.
4. **Spread over failure domains (P1).** Three servers created at once in spread group `db` land in one provider
   placement group (Hetzner) without a race. *Test:* 5 concurrent creates against the double share one group.
5. **A crash mid-create (P1).** The worker dies after the provider accepted the create and before the row was updated;
   the retried step finds the server by its idempotency label and adopts it. *Test:* H02 crash harness; one server.
6. **A dedicated server (P2).** A workspace connects its Hetzner Robot account, picks a server, types its name to
   confirm a wipe; One reinstalls it from rescue mode and bootstraps the agent. *Test:* Robot double, step order.
7. **What it costs (P1).** Before create the wizard shows the monthly estimate; the account page shows running totals;
   a create that would pass the account's `max_monthly_estimate` is refused. *Test:* fake catalogue arithmetic.
8. **A provider quota (P2).** An AWS account at its vCPU quota gets "running On-Demand vCPUs: 32 of 32 used in
   eu-central-1; request an increase in Service Quotas" before any create call. *Test:* fake quota.
9. **Adopt an existing server (P2).** Servers of the account that One did not create are listed; "Adopt" runs H04's
   SSH bootstrap and links power and firewall control. *Test:* adopted server destroy does not delete at the provider.

## 3. Decisions

### 3.1 Contracts: what is shared with the provisioner

1. **Two contracts stay.** `cloud` = general servers that become long-lived One nodes, owned by a workspace, running the
   node agent (H04). `provisioner` = agent machines for platform callers (specs 014–019: tenants and target policies,
   cattle destroyed after a verified export, the instance agent, the mTLS platform API). Owners, lifecycles, enrollment
   and API surfaces differ, so neither folds into the other (Q-H27-1).
2. **One plugin per provider API, implementing both contracts where both are wanted**, sharing its HTTP client, retries,
   rate-limit handling and provider-object helpers: `provisioner-hetzner` also registers the `cloud` provider `hetzner`;
   `provisioner-proxmox` registers `proxmox`; `cloud-digitalocean` may later register a provisioner backend
   ([provisioning spec](../ever-one-platform/specs/provisioning-spec.md) §3.9). Provider-neutral rules both contracts
   use — the label prefix `one.ever.co/` and the idempotency-label digest — get a copy in
   `crates/contracts/cloud::labels`; `crates/cloud-conformance` asserts byte equality with
   `ever_one_provisioner_api::labels::idem_label` so they cannot drift. No existing plugin id, label or table is
   renamed.
3. **Contract v2 is additive.** Existing `CloudProvider` methods keep their signatures; new methods default to
   `CloudError::Unsupported` and `capabilities()` (a closed set) lists what a provider implements (the provisioner's
   `implemented` pattern, spec 014 decision 9). New methods: `catalog`, `create_server` (idempotency key, labels, image,
   provider SSH keys, firewall, network, placement group, IPv4/IPv6 flags, user data), `get_server`, `find_by_labels`,
   `power(on|off|reboot|reset)`, `resize`, `rebuild`, `ensure_firewall`, `ensure_network`, `ensure_placement_group`,
   `ensure_ssh_key`/`delete_ssh_key`, `floating_ip_{ensure,assign,release}`, `load_balancer_{ensure,set_targets,
   delete}`, `price`, `quota`, for bare metal `list_dedicated`, `rescue`, `reinstall`, and **address routing**
   `route_address(ip, server)` / `set_ptr(ip, name)` (failover IPs and routed subnets moved between servers, reverse
   DNS), which H32 consumes for VM hosts (Q-H27-9).
4. **Typed errors** `CloudError::{Invalid, Unauthorized, Forbidden, QuotaExceeded { resource, limit, used },
   OutOfStock { size, region }, RateLimited { retry_after }, Conflict(name), NotFound, Transient, Unsupported}` map to
   H02: `Transient` and `RateLimited` retry (honouring `retry_after`); `OutOfStock` tries the request's next allowed
   zone or region, else fails permanently; `QuotaExceeded`, `Unauthorized`, `Forbidden`, `Invalid` fail permanently with
   the provider's message; `Conflict` re-reads (decision 11).

### 3.2 Accounts and ownership

5. **Who owns a server:**
   - **BYO account** (`scope = byo`): the workspace's own provider account; servers have kind `cloud`; the node fee of
     spec 001 D18 (`ByoServerMinutes`, H24); the provider bills the customer.
   - **Ever-managed, dedicated** (`scope = platform`, `Credentials::Platform`): created in Ever's provider account
     (plugin config, token from `token_env`) for one workspace; kind `managed`; machine time at cost (`NodeMinutes`
     priced from the server's `price`, rate 1, no markup, spec 001 D18); gate `ManagedServer`.
   - **Ever-managed, shared**: created in the **platform service workspace** (`ONE_PLATFORM_WORKSPACE`, staff only),
     pooled (H26) and offered to workspaces as platform targets (H03 decision 6) with H30 isolation. Customer workloads
     never land on the fleet cluster or its servers (architecture §13).
6. **`p_compute.cloud_accounts`** (id `cla_…`): several named accounts per provider per workspace (two Hetzner projects,
   say); credentials sealed as one field map (`ONE_SEAL_KEYS`, address `compute:cloud-account:<id>`); `Credentials`
   gains `Fields(BTreeMap<String, SecretString>)` beside `Platform` and `Token` (`Debug` redacts all). Every
   `p_compute.clouds` row is backfilled as an account named `default`; `/v1/compute/clouds` keeps working over the new
   table; the old table stays.
7. **Credential shapes** (each verified by a read-only call): Hetzner Cloud project token (read/write); Hetzner Robot
   webservice user and password; DigitalOcean token; Vultr API key; Linode token (scopes linodes, firewalls, vpc,
   nodebalancers read/write); Scaleway access key, secret, project id; OVHcloud application key, secret, consumer key,
   endpoint (`ovh-eu`, `ovh-ca`, `ovh-us`); UpCloud API sub-account user and password; **AWS: a cross-account role**
   (`role_arn` plus an external id One generates, assumed from the installation's identity) by default, static access
   keys allowed; GCP service-account key JSON; Azure service principal (tenant, client id, secret, subscription);
   Leaseweb API key; Proxmox API token plus pinned TLS fingerprint. The docs page of each provider ships a
   least-privilege policy (AWS IAM policy JSON, GCP custom role, Azure role definition).
8. **Verification** on connect and nightly: permission probes and a region list; the report lists each permission the
   credential has and lacks against the provider's least-privilege policy; the result (`verified_at`, `verify_report`)
   is stored; a failing account turns `degraded`, blocks new creates and never touches servers.
9. **Account limits** set by the workspace: `max_servers`, `max_monthly_estimate` (hard refusal above it),
   `allowed_regions[]`. Platform accounts default to EU regions for Ever-managed servers (Q-H27-5).

### 3.3 Creating servers

10. **`servers.provision`** (H02 program, exclusivity group `server:<id>`) replaces a create that holds a transaction
    and an advisory lock across the provider call (never hold a transaction across a network call): `reserve` (plan
    limit, account limits, quota, cost estimate; insert the row `status = provisioning` with the enrollment-token hash
    in one short transaction) → `ensure_prereqs` (provider SSH key, firewall, network, placement group: decisions 11–16)
    → `create` (provider call carrying the label `one.ever.co/idem`; a retry first calls `find_by_labels` and adopts) →
    `wait_running` (≤ 10 min, back-off polling) → `attach` (attachments a provider does not take at create) →
    `wait_enrolled` (H04 single-use enrollment; ≤ 15 min) → `register` (node target from the row, H03 decision 5) →
    `cleanup` (provider SSH key removed). `on_fail` destroys only what this program created (proved by labels) and keeps
    the row `failed` with the reason. `POST /v1/compute/servers` answers `201` with the row (`status: provisioning`)
    plus `program_id`.
11. **Find-or-create is race-safe for every provider object** (firewalls, networks, placement groups, SSH keys,
    floating IPs, load balancers): list by name → create → on `Conflict` re-read by name and use it; a full group (a
    Hetzner spread group holds 10 servers) moves to the next name `-2` … `-20`. This generalises what
    `provisioner-hetzner` does for spread groups and firewalls; the conformance suite runs 5 concurrent creates against
    one group name on every provider with groups.
12. **Cloud-init** grows from `servers.rs::user_data` (single-use enrollment token with a 1-day expiry; the metadata
    cut-off unit), per image family, installing the agent by H04's paths; ≤ 16 KiB; no other secret. Optional workspace
    **cloud-init snippets** (`p_compute.cloud_init_snippets`, ≤ 8 KiB, YAML-validated, never secret — the console says
    so) go in a separate multipart part that runs after the agent enrolls, so a snippet cannot edit the enrollment
    stanza.
13. **SSH at the provider:** the server's H04 key pair (generated per server, private half sealed) has its public half
    registered as provider key `ever-<server id>` for the create and deleted afterwards. Providers that require a root
    password (Linode) get a random 32-byte one that is never stored; cloud-init disables password login.
14. **Provider firewall** (the outer layer; H04 and H30 own the host firewall): one per (account, region, pool or
    `default`), labelled `one.ever.co/managed-by=ever-one`: inbound TCP 80/443 and UDP 443; the H06 node ports actually
    allocated; the H26 mesh port from the pool's peer addresses only; SSH 22 only from `ssh_allow_cidrs` (default: none
    once the agent has enrolled; open from One's egress addresses while H04 bootstrap needs it); ICMP; all outbound.
    Reconciled on events (`edge.ports_changed`, `pool.peers_changed`); drift is reset (the `ensure_firewall` pattern of
    `provisioner-hetzner`). Providers without firewalls show `firewall: host only`.
15. **Private networks:** one per (account, region, pool) where the provider has them (Hetzner networks and vSwitch,
    DigitalOcean VPC, Vultr VPC, Linode VPC, Scaleway Private Networks, OVHcloud vRack, UpCloud SDN networks, AWS VPC
    subnet, GCP VPC subnet, Azure VNet). H26 uses the private addresses as mesh endpoints; traffic stays inside
    WireGuard.
16. **Placement:** a `spread_group` maps to the provider's primitive: Hetzner spread placement group (10 servers), AWS
    spread placement group (7 per availability zone), GCP spread placement policy, Azure availability set or zones,
    Linode placement group (anti-affinity), Scaleway placement group (`max_availability`), OVHcloud anti-affinity server
    group, UpCloud anti-affinity server group. Providers without one (DigitalOcean, Vultr, Leaseweb, Proxmox) spread over
    zones or hosts best-effort and the console says so. The server records `zone` and `placement_group`, which H26
    (topology keys) and H29 (failure domains) read.
17. **Images:** provider stock images of the OS families H04 supports, amd64 and arm64 where offered; snapshots of the
    same account allowed on BYO accounts. Pre-baked node images (agent and engine inside, spec 020 pipeline) are a later
    optimisation (Q-H27-6).

### 3.4 Catalogues, cost and quotas

18. **Catalogue cache** `p_compute.cloud_catalog`: sizes (vCPU, memory, disk, arch, shared or dedicated CPU, GPU,
    hourly and monthly price, regions where available now), regions (code, city, country, residency `eu|us|other`,
    zones), images (family, version, arch). Refreshed every 6 h per provider — per account where prices or availability
    differ by account (AWS, GCP, Azure, OVHcloud) — and on demand. Stale data shows its age and never blocks a create.
    Every size also gets a provider-neutral class by vCPU and memory band (the existing keys `micro` … `xxl`), so a pool
    template or a manifest can ask for `medium` anywhere; the cheapest size of that class in the region wins.
19. **Price sources**, in order: the provider's pricing API (Hetzner `/pricing`, DigitalOcean sizes, Vultr plans, Linode
    types, Scaleway product catalogue, UpCloud prices, OVHcloud catalogue, AWS Price List Query API, GCP Cloud Billing
    Catalog API, Azure Retail Prices API), else a checked-in rate card per provider with `as_of` (Leaseweb, Hetzner
    dedicated products). `Money` in the provider's currency (minor units, `rust_decimal`); the workspace view converts
    with the installation FX rate (spec 018 `fx_eur_usd`) and labels the conversion.
20. **Estimates:** server + IPv4 + provider backups if enabled, plus the note "egress beyond the provider's allowance is
    billed by the provider"; stored on the row (`price`, `cost_basis`: `provider_pricing` | `rate_card`). Running
    totals per server and per account = estimate × uptime from provider state.
21. **Billing:** BYO = the node fee of spec 001 D18 only; Ever-managed = machine time at cost from `price` (H24 meters);
    never a markup; provider surcharges are passed through only on Ever-managed servers. Ever-managed machine time also
    appears in a monthly Ed25519-signed at-cost statement (spec 018's `CostStatement` format and key) listing price and
    hours per server.
22. **Provider quotas** via `quota(region)` where the API exposes them (DigitalOcean droplet limit, AWS Service Quotas
    for On-Demand vCPUs, GCP regional `CPUS`, Azure compute usages, Scaleway quotas, OVHcloud project quota), checked in
    `reserve`; the refusal names the limit, the usage and where to raise it.

### 3.5 Operating servers

23. **Actions:** `power` (on, off, reboot, reset), `resize` (refuses a smaller disk; downtime; pooled nodes drain first,
    H26), `rebuild` (reinstall the image: wipes; typed confirmation, export offer, H04 re-enrollment), `protect`
    (provider delete protection where supported; on for Ever-managed servers).
24. **Destroy** (`servers.destroy`): drain (H05/H26; data-bearing work refuses without an export or a typed
    `--no-export`, H01 decision 11) → `agent.uninstall` → provider delete (idempotent; `get_server` confirms absence) →
    release floating IPs, load-balancer targets, group membership → tombstone. **One never deletes at the provider what
    it did not create:** adopted servers are only detached unless the user ticks "also delete at the provider" and types
    the name.
25. **Reconcile** (`cloud.reconcile`, every 5 min per account): provider state → `power_state`, `provider_status`; gone
    at the provider → `missing` with event `server.missing` (row kept); labelled by One but unknown → event
    `server.orphan_found`, never deleted
    (spec 018 decision 11); firewall and group drift reset. Each account spends at most half of the provider's published
    rate limit (Hetzner Cloud 3,600 requests per hour) and honours `RateLimit-*` and `Retry-After`.
26. **Adopt:** servers of a connected account without One's labels are listed; "Adopt" runs H04's SSH bootstrap (or
    shows the paste command) and links provider control; kind `cloud`, `provisioning = adopted`.

### 3.6 Bare metal

27. **Hetzner dedicated** (plugin `cloud-hetzner-robot`, Robot webservice): list the account's servers; adopt as they are
    (H04 bootstrap) or **reinstall** (`servers.reinstall`: typed server name → activate rescue with the server's public
    key → hardware reset → wait for SSH in rescue → run the OS installer with One's own install configuration (RAID 1 on
    two equal disks, else one disk; Debian 12 or Ubuntu 24.04; ext4) → reboot → wait for SSH → child
    `servers.bootstrap` (H04) → register). Reverse DNS; the Robot firewall (stateless, ≤ 10 rules) mapped from decision
    14; vSwitch for private networking. **Ordering** new dedicated servers through the API is off (Q-H27-3).
27a. **Install profiles** for `servers.reinstall` (every bare-metal provider): `default` (above) and **`vm-host`** for
    H31 (Q-H31-14): Ubuntu 24.04 only (a kernel ≥ 6.8; Debian 12's is too old for H31), a 64 GiB RAID 1 root and the
    rest of both disks as one unformatted RAID 1 partition that H31/H32 turn into the LVM thin pool. H31 asks for it by
    name; the profile is part of each provider plugin's install configuration.
28. **Leaseweb** (`cloud-leaseweb`): list dedicated servers, power cycle, launch an OS installation through the API, then
    H04 bootstrap. **OVHcloud dedicated** reinstall goes through the same `cloud-ovh` plugin. Bare-metal servers are
    nodes like any other (H26 pools) and later VM hosts (H31). Provider-specific host networking (vSwitch VLAN
    interfaces, netplan on bare metal, failover-IP routing) stays inside each provider plugin's install configuration
    and `route_address`.

### 3.7 Providers and clients

29. **Plugins** (each registers id, display name, capabilities, credential schema): `provisioner-hetzner` (+ `hetzner`,
    exists), `cloud-hetzner-robot`, `cloud-digitalocean` (exists, extended), `cloud-vultr`, `cloud-linode`,
    `cloud-scaleway`, `cloud-ovh`, `cloud-upcloud`, `cloud-aws`, `cloud-gcp`, `cloud-azure`, `cloud-leaseweb`,
    `provisioner-proxmox` (+ `proxmox`, exists: VMs on a user's Proxmox VE cluster as nodes), `cloud-fake`. More
    providers follow as plugins from the `cloud-template` crate.
30. **Clients:** official Rust SDKs where they exist under allowed licences (AWS SDK for Rust, Apache-2.0; Google Cloud
    client libraries for Rust, Apache-2.0; Azure SDK for Rust `azure_identity`/`azure_core`, MIT, with the compute REST
    API), each built on `crates/outbound` so the manifest's outbound hosts bound every request; otherwise typed REST
    clients on `crates/outbound` (the `provisioner-hetzner` `api.rs` pattern: retries, pagination, rate limits).
31. **Vendor-neutral surfaces:** provider names appear only inside each provider plugin's own UI and docs page.
32. **Provider-side hardening defaults:** instance metadata requires session tokens with a hop limit of 1 where the
    provider offers it (AWS IMDSv2), so containers cannot reach it even before the metadata cut-off unit runs; no
    instance role, service account or managed identity is attached (GCP: no service account; Azure: no identity) unless
    the user picks one; provider delete protection on Ever-managed servers (decision 23). Provider security services
    (threat detection agents and the like) are never enabled by One.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/contracts/cloud` | T1 | v2 methods with defaults, `Capabilities`, `CloudError`, `Credentials::Fields`, `Catalog`, `CreateServer`, provider-object types, `labels` |
| `crates/plugins/compute` | T4 | `cloud_accounts`, catalogue cache, programs, estimates, reconcile, adopt, snippets, routes |
| `crates/plugins/provisioner-hetzner`, `provisioner-proxmox`, `cloud-digitalocean` | T4 | `cloud` v2 registrations sharing their clients |
| `crates/plugins/cloud-{hetzner-robot,vultr,linode,scaleway,ovh,upcloud,aws,gcp,azure,leaseweb,fake}` | T4 | new providers |
| `crates/plugins/cloud-template` | — | copyable skeleton (not compiled into the server) |
| `crates/provisioner-mocks` | T6 | HTTP doubles for every provider's used subset (the existing Hetzner and Proxmox pattern) |
| `crates/cloud-conformance` | T6 | scenario suite (decision 11 race, crash adoption, firewall drift, quota, rate limit, absence after delete) |
| `packages/plugins/compute` | — | accounts page, server wizard with prices, provider panels |

## 5. Surfaces

REST: `/v1/compute/cloud-accounts` (create, list, get, update, delete, `:verify`),
`/v1/compute/cloud-accounts/{id}/catalog?kind=size|region|image`, `…/quota?region=`, `…/unmanaged-servers`,
`/v1/compute/servers` (exists; create gains `account`, `image`, `pool`, `spread_group`, `ipv4`, `ipv6`, `snippet`;
answers with `program_id`), `/v1/compute/servers/{id}/{power|resize|rebuild|protect|adopt}`,
`/v1/compute/servers/estimate` (dry run), `/v1/compute/cloud-init-snippets`, `/v1/compute/clouds` (exists, kept).
CLI: `ever-one cloud accounts|catalog|quota`, `ever-one servers create|power|resize|rebuild|adopt|destroy|estimate`.
MCP tools for each; the assistant confirms destroy, rebuild and reinstall. Permissions: `compute:manage`, new
`cloud:accounts` (owners and admins: credential writes), `cloud:operate` (power, resize).

## 6. Acceptance criteria

- **A-H27-1** Existing compute tests pass; `cloud-digitalocean`'s existing trait impl compiles unchanged; the old
  `/v1/compute/clouds` routes behave the same over `cloud_accounts`.
- **A-H27-2** `cloud-conformance` passes on `cloud-fake` (every capability) and on each provider's HTTP double for the
  capabilities it claims.
- **A-H27-3** A crash at every `servers.provision` step yields exactly one provider server per request and no orphan
  (H02 harness, fake counters); control: without the idempotency label the duplicate is detected.
- **A-H27-4** 5 concurrent creates in one spread group share one group; 11 make two groups (`-2`).
- **A-H27-5** No credential value appears outside sealed columns: rows, logs, events, errors (planted-secret scan with a
  control that writes one into a log).
- **A-H27-6** User data ≤ 16 KiB and carries only the single-use enrollment token (scan).
- **A-H27-7** Firewall drift is reset; ports follow H06/H26 events; SSH is closed after enrollment by default (port
  probe on the double's rule set).
- **A-H27-8** Destroying an adopted server makes zero provider delete calls; with the typed opt-in, exactly one.
- **A-H27-9** Reconcile: `missing` keeps the row and emits an event; orphans emit events with zero deletes; under a
  429 storm the account stays within its rate budget.
- **A-H27-10** Estimates equal price × hours on the fake catalogue; `max_monthly_estimate` and provider quota refusals
  name the limit.
- **A-H27-11** Live tier: create → enrolled → destroy on at least five providers (Hetzner Cloud, DigitalOcean, Vultr,
  Linode, Scaleway); a sweeper deletes anything labelled `one.ever.co/live-test=true` older than 2 h.
- **A-H27-12** Hetzner dedicated reinstall on the Robot double refuses without the typed name and runs the steps of
  decision 27 in order, ending enrolled.
- **A-H27-13** No database transaction is open during any provider call (a test hook checks `pg_stat_activity` during
  fake calls); control: the pre-H27 create path shows one.
- **A-H27-14** Every action is reachable on REST, CLI, MCP and the console (surface-parity test).
- **A-H27-15** On the Robot double a failover IP moves between two dedicated servers through `route_address` and its
  reverse DNS follows `set_ptr`; providers without the capability answer `Unsupported`.
- **A-H27-16** Defaults of decision 32 hold on the AWS, GCP and Azure doubles (metadata tokens required with hop limit
  1, no role or identity attached); control: a request naming a role attaches exactly that one.
- **A-H27-17** A reinstall with the `vm-host` profile on the Robot double writes Ubuntu 24.04, a 64 GiB RAID 1 root and
  one unformatted RAID 1 partition with the remaining space (the `default` profile's whole-disk layout as control).

## 8. Not in this spec (named)

Provider block volumes (the contract leaves room; H13 decides use); floating IPs and load balancers as VM-layer
products (H32; this spec only uses them for H26 edges); the host firewall (H30); buying servers or contracts
(Q-H27-3); provider-managed Kubernetes services (attach them through H07; H28 builds clusters on servers); spot and
preemptible instances (later); GPU sizes beyond the catalogue flag (later); object storage at providers (H15, H34);
cross-provider price comparison (later); provider private-link endpoints (later).

## 10. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H27-1 | The `cloud` and `provisioner` contracts | Two contracts, one plugin per provider API implementing both (decisions 1–2); the provisioner's agent-machine types and its platform-API conformance stay untouched. The provider code is shared. |
| Q-H27-2 | AWS credentials | Cross-account role with an external id; static keys allowed. |
| Q-H27-3 | Ordering dedicated servers or buying VPS plans through provider APIs | Off: adopt and reinstall only, because ordering commits money and contracts. |
| Q-H27-4 | Catalogue refresh | Every 6 h and on demand. |
| Q-H27-5 | Regions for Ever-managed servers | EU (Hetzner Falkenstein, Nuremberg, Helsinki) until staff add others. |
| Q-H27-6 | Pre-baked node images | Not used: stock images + cloud-init. |
| Q-H27-7 | Providers that carry Ever-managed capacity on the hosted installation | Hetzner Cloud and Hetzner dedicated; every other provider is BYO-only until staff add a platform account. |
| Q-H27-8 | Live-tier spend | Smallest size per provider, ≤ 10 minutes per provider per nightly run, sweeper every run. |
| Q-H27-9 | Where address routing lives | In `crates/contracts/cloud` (the bare-metal providers are `cloud` plugins); H32 consumes it from there. |
| Q-H27-10 | Reinstall layout for VM hosts (Q-H31-14) | A `vm-host` install profile beside `default` (decision 27a): Ubuntu 24.04, 64 GiB RAID 1 root, the rest as one unformatted RAID 1 partition. |

## 11. Constitution check

I (one contract per seam, providers are plugins meeting there; `cloud-fake` is the second provider of every capability)
✓ · II (AWS SDK and Google Cloud libraries Apache-2.0, Azure SDK MIT; everything else in-house over `crates/outbound`)
✓ · III (adopted servers never deleted at the provider; export before destroy; BYO accounts stay the customer's) ✓ · IV
(server, account and program states live) ✓ · V (catalogue reads from cache; provider calls never inside a request
transaction, A-H27-13) ✓ · VI ✓ · VII (doubles, conformance, crash harness, controls) ✓ · VIII (no provider is required;
self-hosters configure their own platform accounts or none) ✓ · IX ✓ · XII (one docs page per provider) ✓ · XIII (D-H0)
✓. Additional constraint (vendor-neutral copy): decision 31.
