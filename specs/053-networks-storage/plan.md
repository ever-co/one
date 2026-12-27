# Plan H32: networks and block storage

Spec: [spec.md](spec.md). Constitution check: spec §10. Needs H31 (hosts, VMs, `Machines`, `NicPlumbing`), H06
(`crates/contracts/edge`, DNS providers), H27's `cloud` contract v2 for floating addresses (its fake suffices for
tests); KMS wrapping switches on when H34's `Kms` slot is filled.

## 1. Data model

`vms` plugin (expand migrations on H31's tables):

```sql
-- p_vms.volumes already has kind ('boot','data'), dek_sealed, key_ref, backend, io
ALTER TABLE p_vms.volumes ADD COLUMN name TEXT, ADD COLUMN attach_index INT,
  ADD COLUMN io_override JSONB, ADD COLUMN purge_after TIMESTAMPTZ;
CREATE TABLE p_vms.snapshots (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, volume_id TEXT NOT NULL, host_id TEXT NOT NULL,
  lv TEXT NOT NULL, consistent BOOLEAN NOT NULL, paused_ms INT, exclusive_gib NUMERIC(12,3),
  state TEXT NOT NULL CHECK (state IN ('creating','ready','archiving','deleting','deleted')),
  archive JSONB,                                          -- {destination, key, sha256, recipient}
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ);
```

`networks` plugin (`p_networks`):

```sql
CREATE TABLE p_networks.networks (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, location_id TEXT NOT NULL,
  name TEXT NOT NULL, ipv4 CIDR NOT NULL, ula CIDR NOT NULL, is_default BOOLEAN NOT NULL DEFAULT false,
  generation BIGINT NOT NULL DEFAULT 1, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (workspace_id, location_id, name));
CREATE TABLE p_networks.workspace_ula (workspace_id TEXT PRIMARY KEY, prefix48 CIDR NOT NULL UNIQUE);
CREATE TABLE p_networks.nics (id TEXT PRIMARY KEY, vm_id TEXT NOT NULL, network_id TEXT NOT NULL, idx INT NOT NULL,
  mac MACADDR NOT NULL, ipv4 INET NOT NULL, ula INET NOT NULL, host_id TEXT NOT NULL,
  UNIQUE (network_id, ipv4), UNIQUE (vm_id, idx));
CREATE TABLE p_networks.peerings (a TEXT, b TEXT, PRIMARY KEY (a, b), CHECK (a < b));
CREATE TABLE p_networks.host_keys (network_id TEXT, host_id TEXT, public_key TEXT NOT NULL,
  rotated_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (network_id, host_id));
CREATE TABLE p_networks.psks (network_id TEXT, host_a TEXT, host_b TEXT, psk_sealed TEXT NOT NULL,
  rotated_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (network_id, host_a, host_b), CHECK (host_a < host_b));
CREATE TABLE p_networks.firewalls (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, location_id TEXT NOT NULL,
  name TEXT NOT NULL, network_default_of TEXT, generation BIGINT NOT NULL DEFAULT 1);
CREATE TABLE p_networks.rules (id TEXT PRIMARY KEY, firewall_id TEXT NOT NULL, position INT NOT NULL,
  direction TEXT NOT NULL CHECK (direction IN ('in','out')), action TEXT NOT NULL CHECK (action IN ('allow','deny')),
  protocol TEXT NOT NULL CHECK (protocol IN ('tcp','udp','icmp','any')), port_from INT, port_to INT,
  peer_cidr CIDR, peer_network TEXT, peer_group TEXT,
  CHECK (num_nonnulls(peer_cidr, peer_network, peer_group) = 1));
CREATE TABLE p_networks.nic_firewalls (nic_id TEXT, firewall_id TEXT, PRIMARY KEY (nic_id, firewall_id));
CREATE TABLE p_networks.ipv4_blocks (id TEXT PRIMARY KEY, location_id TEXT NOT NULL, host_id TEXT,
  cidr CIDR NOT NULL UNIQUE, kind TEXT NOT NULL CHECK (kind IN ('host-routed','failover')), provider_ref TEXT,
  monthly_price_minor BIGINT);
CREATE TABLE p_networks.addresses (id TEXT PRIMARY KEY, workspace_id TEXT, block_id TEXT NOT NULL, ip INET NOT NULL UNIQUE,
  kind TEXT NOT NULL CHECK (kind IN ('public','floating')), nic_id TEXT, routed_host TEXT, ptr TEXT,
  allocated_at TIMESTAMPTZ, released_at TIMESTAMPTZ);
CREATE TABLE p_networks.lbs (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, location_id TEXT NOT NULL,
  name TEXT NOT NULL, instances INT NOT NULL DEFAULT 2 CHECK (instances BETWEEN 2 AND 8), network_id TEXT NOT NULL,
  floating_address_id TEXT, hostname TEXT NOT NULL UNIQUE, routes JSONB NOT NULL, algorithm TEXT NOT NULL,
  active_instance TEXT, generation BIGINT NOT NULL DEFAULT 1);
CREATE TABLE p_networks.lb_instances (lb_id TEXT, vm_id TEXT, state TEXT NOT NULL, PRIMARY KEY (lb_id, vm_id));
CREATE TABLE p_networks.lb_members (lb_id TEXT, target TEXT NOT NULL,       -- nic id or private address
  ports INT[] NOT NULL, health JSONB NOT NULL, PRIMARY KEY (lb_id, target));
CREATE TABLE p_networks.vpn_peers (id TEXT PRIMARY KEY, network_id TEXT NOT NULL, name TEXT NOT NULL,
  public_key TEXT NOT NULL, ipv4 INET NOT NULL, gateway_host TEXT NOT NULL);
CREATE TABLE p_networks.host_state (host_id TEXT PRIMARY KEY, generation BIGINT NOT NULL, applied BIGINT NOT NULL,
  applied_at TIMESTAMPTZ);
```

`sealed_columns`: `psks.psk_sealed`. Ids: `net_`, `nic_`, `fw_`, `fwr_`, `ipb_`, `ip_`, `lb_`, `vpn_`, `snap_` + ULID.

## 2. Contracts

- `crates/contracts/vm`: `NicConfig { mac, ipv4, ula, ipv6_public, routes, mtu, firewall_ids, dns }`;
  `VolumeAttach { volume, index, read_only }`; events `vms.vm_placed`, `vms.vm_moved`, `vms.vm_deleted` (consumed by
  `networks` to recompute host state).
- `crates/contracts/node-proto`: `net.apply { generation, networks[] { id, ns, wg { listen_port, peers[] { public_key,
  endpoint, psk: Secret, allowed_ips } }, nics[], routes, nat, firewalls (compiled nft text per NIC), dns_records },
  address_routes[] }` → result `{ applied, public_keys { network → key } }`; `volume.attach|detach|snapshot|revert|
  archive` (archive is an agent task streaming tar → zstd → age to a presigned multipart upload).
- `crates/contracts/kms` (H34): `Kms::encrypt(key, data_key, context {workspace, volume})` / `decrypt`; the `vms`
  plugin uses it when the slot is filled, else the ring.
- `crates/contracts/cloud` (H27 v2, unchanged here): `floating_ip_assign(ip, server)` moves a failover address to a
  host's provider server; reverse DNS; `p_networks.ipv4_blocks` rows are written from the provider's address listing
  at onboarding.
- `crates/contracts/edge` (H06): LB instances receive `edge.apply` with `http_routes` and `l4_routes`; this spec needs
  `l4_routes[].proxy_protocol: none|v2` and upstream `health` blocks — additive fields H06 accepts.

## 3. Agent (`vnet`, `disk`)

- Network namespace per network on the host; WireGuard interfaces created and keyed through netlink (`wireguard`
  generic netlink family with the `neli`/`rtnetlink` crates, MIT); the private key is generated in the agent, set
  in the kernel and dropped from memory; the agent reads public keys back from the kernel after restarts. Each
  interface is created in the host namespace (so its UDP socket stays on the uplink) and moved into the network
  namespace; listen ports come from 52000–59999 per host (H26's pool mesh keeps 51820).
- nftables programs are rendered by `networks` (pure Rust compiler, unit-tested) and loaded with `nft -f -` as one
  transaction per table (`table inet ever_fw` per NIC, `table inet ever_nat` per network namespace, counters for
  egress in `table inet ever_meter`); counters are read every 60 s and shipped as metrics frames.
- Resolver: `hickory-server` bound to the gateway addresses inside each network namespace, zone data from
  `net.apply`.
- `disk`: `lvcreate -s` thin snapshots; consistent mode = VMM `vm.pause` → snapshot → `vm.resume`; exclusive extents
  from the thin pool metadata snapshot; hotplug through the VMM API.

## 4. Programs (H02)

| Program | Steps |
|---|---|
| `networks.host` | reconciler per host: `compute` (desired state from rows) → `apply` (`net.apply`) → `record_keys` → `wait`; woken by a NIC, firewall, peering, address, LB or VM placement change |
| `networks.rotate` | daily scan; per (network, host) older than 30 days: signal its host program with `rotate`; PSKs re-made per pair |
| `addresses.move` | `route` (H27 `floating_ip_assign`) → `wait_routed` (≤ 60 s) → `rewrite_nat` (both hosts) → `done` |
| `lbs.converge` | `instances` (H31 `Machines.create` in a spread group; replace failed ones) → `edge` (compile routes, members, health into `edge.apply` per instance) → `dns` (AAAA/A via H06) → `watch` (failover: move the floating IPv4 after 3 failed probes in 6 s) |
| `volumes.attach` | `locate` → `move?` (H31 `vms.move` volume path) → `unwrap_key` → `attach` (hotplug or next start) |
| `volumes.rewrap` | per KMS key version change: batch of 100 volumes per step: unwrap old, wrap new, compare-and-set `key_ref` |
| `volumes.rekey` | `snapshot_guard` → `reencrypt` (agent task, LUKS2 online re-encryption, 100 MB/s) → `swap_key` |
| `snapshots.archive` | `open` → `stream` (agent task) → `verify` → `record` |

Schedules: `networks.meter` (hourly: IPv4 hours, egress), `vms.snapshots.meter` (hourly), `volumes.purge` (hourly).

## 5. Frontend

`packages/plugins/networks`: Networks (list, detail with NICs and peers, VPN peer config download), Firewalls (rule
editor with group pickers, "who can reach this NIC" view), Addresses (blocks, allocate, move, PTR), Load balancers
(routes, members with live health, instance state, hostnames). `packages/plugins/vms` gains Volumes and Snapshots
pages and VM tabs "Volumes" and "Network" (with the durability statement).

## 6. Tests

`vmhost-fake` extended with network and snapshot commands; the firewall compiler and IPAM as pure units (property
tests: no overlap, no NIC left open between rule sets); the KVM tier with two sandbox hosts for tunnels, captures,
LB failover and moves; H27's provider fakes for floating addresses; H06's `edge-sandbox` for ACME on LB instances.

## 7. Phases

1. Data volumes: attach/detach/grow/move/delete (A-H32-1).
2. Keys on KMS + rewrap/rekey (A-H32-2, 3) — the ring path first, KMS when H34 is built.
3. Snapshots and archives (A-H32-4).
4. Networks, IPAM, tunnels, `net.apply`, DNS (A-H32-5, 6, 11, 13).
5. Firewalls (A-H32-7).
6. IPv4: NAT, public, floating (A-H32-8).
7. Load balancers (A-H32-9, 10); VPN peers (A-H32-14).
8. Meters, quotas, surfaces, console, docs (`docs/platform/networks.md`, `volumes.md`) (A-H32-12, 15).
