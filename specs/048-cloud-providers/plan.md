# Plan H27: cloud providers

Spec: [spec.md](spec.md).

## 1. Data (`compute` plugin migrations)

```sql
CREATE TABLE p_compute.cloud_accounts (
  id TEXT PRIMARY KEY,                          -- cla_…
  workspace_id TEXT NOT NULL,                   -- the platform service workspace for platform accounts
  provider TEXT NOT NULL, name TEXT NOT NULL,
  scope TEXT NOT NULL CHECK (scope IN ('byo','platform')),
  credentials_sealed TEXT,                      -- NULL for platform accounts (token_env in plugin config)
  status TEXT NOT NULL DEFAULT 'unverified' CHECK (status IN ('unverified','ok','degraded')),
  verified_at TIMESTAMPTZ, verify_report JSONB,
  max_servers INT, max_monthly_estimate_minor BIGINT, currency TEXT, allowed_regions TEXT[],
  ssh_allow_cidrs CIDR[] NOT NULL DEFAULT '{}',
  rate_budget JSONB NOT NULL DEFAULT '{}',      -- tokens, window, last provider headers
  managed_until TIMESTAMPTZ,                    -- spec 013 hourly meter cursor (moved from clouds)
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX cloud_accounts_name ON p_compute.cloud_accounts (workspace_id, provider, name)
  WHERE deleted_at IS NULL;
-- backfill: INSERT … SELECT workspace_id, provider, 'default', 'byo', token_sealed (re-sealed to the new address) FROM p_compute.clouds

CREATE TABLE p_compute.cloud_catalog (
  provider TEXT NOT NULL, account_scope TEXT NOT NULL,   -- 'public' or an account id
  kind TEXT NOT NULL CHECK (kind IN ('size','region','image')),
  key TEXT NOT NULL, data JSONB NOT NULL, price JSONB, available_in TEXT[],
  source TEXT NOT NULL, refreshed_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (provider, account_scope, kind, key)
);

CREATE TABLE p_compute.provider_objects (
  id TEXT PRIMARY KEY,                          -- pob_…
  account_id TEXT NOT NULL REFERENCES p_compute.cloud_accounts(id),
  kind TEXT NOT NULL CHECK (kind IN ('firewall','network','placement_group','ssh_key','floating_ip','load_balancer',
    'address')),                                -- 'address': failover IPs and routed subnets (H32 records its orders here)
  provider_id TEXT NOT NULL, name TEXT NOT NULL, region TEXT, scope JSONB NOT NULL DEFAULT '{}',
  created_by_one BOOLEAN NOT NULL, members INT NOT NULL DEFAULT 0,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX provider_objects_name ON p_compute.provider_objects (account_id, kind, name) WHERE deleted_at IS NULL;

ALTER TABLE p_compute.servers
  ADD COLUMN account_id TEXT REFERENCES p_compute.cloud_accounts(id),
  ADD COLUMN status TEXT NOT NULL DEFAULT 'ready'
    CHECK (status IN ('provisioning','ready','failed','missing','deleting')),
  ADD COLUMN provisioning TEXT NOT NULL DEFAULT 'attached' CHECK (provisioning IN ('created','adopted','attached')),
  ADD COLUMN image TEXT, ADD COLUMN arch TEXT, ADD COLUMN zone TEXT, ADD COLUMN placement_group TEXT,
  ADD COLUMN ipv6 TEXT, ADD COLUMN private_ipv4 TEXT,
  ADD COLUMN power_state TEXT, ADD COLUMN provider_status TEXT, ADD COLUMN provider_checked_at TIMESTAMPTZ,
  ADD COLUMN price JSONB, ADD COLUMN cost_basis TEXT, ADD COLUMN protected BOOLEAN NOT NULL DEFAULT false,
  ADD COLUMN program_id TEXT, ADD COLUMN failure TEXT;

CREATE TABLE p_compute.cloud_init_snippets (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL,
  body TEXT NOT NULL CHECK (octet_length(body) <= 8192),
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
```

`p_compute.clouds` stays; the hourly connected-cloud meter (spec 013) reads `cloud_accounts.managed_until` after the
backfill, and `/v1/compute/clouds` reads and writes the account named `default`.

## 2. Contract v2 (`crates/contracts/cloud`)

```rust
pub enum Capability { Catalog, CreateServer, FindByLabels, Power, Resize, Rebuild, Firewall, Network,
  PlacementGroup, SshKey, FloatingIp, LoadBalancer, Price, Quota, Dedicated, Rescue, Reinstall, AddressRouting }
pub enum Credentials { Platform, Token(String), Fields(BTreeMap<String, SecretString>) }
pub struct CreateServer { pub name: String, pub size: String, pub region: String, pub zone: Option<String>,
  pub image: String, pub ssh_keys: Vec<String>, pub firewall: Option<String>, pub network: Option<String>,
  pub placement_group: Option<String>, pub ipv4: bool, pub ipv6: bool, pub user_data: String,
  pub labels: BTreeMap<String, String>, pub idempotency: IdempotencyKey }
pub struct ServerView { pub id: String, pub status: ProviderStatus, pub power: PowerState, pub ipv4: Option<String>,
  pub ipv6: Option<String>, pub private_ipv4: Option<String>, pub zone: Option<String>, pub labels: BTreeMap<..> }
pub struct Catalog { pub sizes: Vec<SizeV2>, pub regions: Vec<RegionV2>, pub images: Vec<Image> }
pub struct PriceQuote { pub hourly: Money, pub monthly: Money, pub extras: Vec<(String, Money)>, pub source: PriceSource, pub as_of: OffsetDateTime }
pub struct FirewallSpec { pub name: String, pub inbound: Vec<Rule>, pub labels: .. }   // Rule { proto, ports, sources }
```

Each new trait method has a default returning `CloudError::Unsupported`; `capabilities()` must list exactly the methods a
provider overrides (a test per plugin calls every listed capability on its double and every unlisted one expecting
`Unsupported`). `labels::idem_label` mirrors the provisioner's; `crates/cloud-conformance` asserts equality.

## 3. Programs (H02) in `compute`

| Program | Group / mode | Steps |
|---|---|---|
| `servers.provision` | `server:<id>` / Refuse | `reserve` → `ensure_prereqs` → `create` (adopt by `find_by_labels` on retry) → `wait_running` → `attach` → `wait_enrolled` → `register` → `cleanup`; `on_fail` = delete own server and own objects |
| `servers.reinstall` | `server:<id>` / Refuse | `confirm` (NeedsHuman, typed name) → `rescue` → `reset` → `wait_ssh_rescue` → `install_os` → `reboot` → `wait_ssh` → `bootstrap` (child H04) → `register` |
| `servers.destroy` | `server:<id>` / Supersede | `drain` (child H26 or H05) → `uninstall` → `provider_delete` (own only, or opted in) → `confirm_absent` → `release_objects` → `tombstone` |
| `servers.resize` / `servers.rebuild` / `servers.power` | `server:<id>` / Queue | drain when pooled → act → wait → re-enroll (rebuild) → uncordon |
| `cloud.reconcile` (one per account) | `cloud-account:<id>` / Queue | `list_servers` → classify (ok, missing, orphan, drift) → reset drift → events → wait 5 min |
| `cloud.catalog_refresh` (schedule, 6 h) | — | per provider/account: fetch, normalise, upsert, drop rows not seen twice |

Provider calls happen outside database transactions (decision 10): steps read inputs, call out, then write results in a
fresh short transaction. The rate budget is a token bucket per account stored in `rate_budget`,
refilled from provider headers.

## 4. Provider plugins

| Plugin | Client | Notes |
|---|---|---|
| `provisioner-hetzner` (+ `hetzner`) | existing `api.rs` | firewalls, networks, spread groups (10), floating IPs, load balancers, `/pricing` |
| `cloud-hetzner-robot` | REST (Robot webservice, basic auth) | dedicated list, rescue, reset, reverse DNS, firewall, vSwitch; install config template in the crate |
| `cloud-digitalocean` | existing | + VPC, cloud firewalls, reserved IPs, load balancers, sizes with price |
| `cloud-vultr` | REST v2 | VPC 2.0, firewall groups, reserved IPs, load balancers |
| `cloud-linode` | REST v4 | VPC, cloud firewalls, placement groups, NodeBalancers, random root password |
| `cloud-scaleway` | REST | private networks, security groups, placement groups, flexible IPs, load balancers, product catalogue |
| `cloud-ovh` | REST (signed requests) | Public Cloud instances, private networks (vRack), server groups, dedicated reinstall |
| `cloud-upcloud` | REST | SDN private networks, firewall rules, server groups, prices |
| `cloud-aws` | AWS SDK for Rust (EC2, STS, Pricing, Service Quotas) | security groups, VPC subnets, spread placement groups, Elastic IPs, NLB |
| `cloud-gcp` | Google Cloud client libraries for Rust (Compute, Billing Catalog) | firewall rules by network tag, subnets, spread placement policies, static IPs, network LB |
| `cloud-azure` | `azure_identity` + compute/network REST | NSGs, VNets, availability sets/zones, public IPs, LB; Retail Prices API |
| `cloud-leaseweb` | REST | dedicated list, power, install, private networks |
| `provisioner-proxmox` (+ `proxmox`) | existing | VMs from a template on a user's cluster; node pinning as placement |
| `cloud-fake` | in memory | every capability; faults: slow boot, out of stock, quota, uniqueness race, 429 storm, vanishing server |

## 5. Frontend (`packages/plugins/compute`)

Accounts page (connect with a provider-specific form and the least-privilege policy shown, verify report, limits,
running cost); server wizard: account → region (residency badge) → size (live price, arch, availability) → image →
pool/spread group → network and firewall summary → snippet → review (estimate, what will be created) → create (program
timeline); server detail "Provider" panel (power, resize, rebuild, protect, provider status, cost to date); "Unmanaged
servers" list with Adopt.

## 6. Tests

`cloud-conformance` against `cloud-fake` and every double (`crates/provisioner-mocks` gains doubles per provider's used
endpoints); H02 crash harness for every program step; planted-secret scan over rows, logs and events; live tier
(`live.yml`, one job per provider, skipped without credentials) with the sweeper.

## 7. Phases

1. Contract v2, `cloud-fake`, conformance skeleton, accounts table and backfill (A-H27-1, 2, 5).
2. Programs: provision, destroy, reconcile, adopt; estimates and quotas (A-H27-3, 6, 8, 9, 10, 13).
3. Hetzner Cloud (`provisioner-hetzner` registration) and DigitalOcean v2 with firewall, network, groups (A-H27-4, 7).
4. Vultr, Linode, Scaleway, UpCloud (live tier: A-H27-11).
5. Hetzner dedicated, Leaseweb, OVHcloud (A-H27-12).
6. AWS, GCP, Azure, Proxmox registration.
7. Console wizard, docs per provider, surface parity (A-H27-14).
