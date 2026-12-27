# Spec H32: Networks and block storage — encrypted volumes, snapshots, private networks, firewalls, load balancers, public addresses

**Parents:** [H31](../052-virtual-machines/spec.md) (hosts, VMs, boot volumes, `NicPlumbing`, `Machines`, service
workspace, moves), [H06](../027-edge-domains-tls/spec.md) (the `edge` contract: HTTP and layer-4 routes, ACME, domains,
DNS providers), [H04](../025-node-agent/spec.md) (command channel, node CA), [H34](../055-object-storage-kms/spec.md)
(KMS), [H27](../048-cloud-providers/spec.md) (`cloud` contract v2: `floating_ip_*`, reverse DNS, vSwitch; the platform
service workspace), H26 (node-pool mesh — a separate trust domain), [architecture](../hosting/01-target-architecture.md)
§7.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Encrypted data volumes**: create, attach and detach (hotplug), grow, move between hosts, delete | `vms` plugin (H31), `p_vms.volumes` kind `data`; agent `disk` |
| **Snapshots**: instant thin snapshots, consistent mode, restore, revert, encrypted archives off the host | `p_vms.snapshots` |
| **Keys on the workspace's KMS key** (H34), re-wrap on rotation, optional re-key | `vms`; `crates/contracts/kms` slot |
| **Private networks**: IPAM (private IPv4 + ULA IPv6), routed L3, IPv6 first | new plugin `networks` (`p_networks`) |
| **Encrypted tunnels between hosts**: WireGuard per network per host | agent `vnet`; `node-proto` `net.apply` |
| **IPv4**: egress NAT, public IPv4 (1:1), floating IPv4 | `p_networks.addresses`, `p_networks.ipv4_blocks` |
| **Firewalls**: stateful, ingress and egress, member groups | `p_networks.firewalls`, `p_networks.rules` |
| **Load balancers**: L7 (HTTP/HTTPS) and L4 (TCP/UDP) with health checks, on H06's edge | `networks` + LB instance VMs (H31 `Machines`) |
| **Private DNS** and **VPN peers** | agent resolver in each network namespace; `p_networks.vpn_peers` |
| **Meters**: data volumes (H31's `VolumeGibHours`), snapshots, IPv4, egress | `crates/contracts/billing` |

## 2. User scenarios

1. **Encrypted data volume (P1).** A 200 GiB volume is attached to running `db-1`, formatted and mounted; later it is
   detached and attached to `db-2` on another host (moved). *Test:* checksum across the move; hotplug on the sandbox.
2. **Snapshot and restore (P1).** A consistent snapshot of `db-1`'s volume, then garbage is written; a new volume is
   restored from the snapshot; a stopped VM's volume is reverted. *Test:* checksums; pause < 1 s.
3. **A private network across hosts (P1).** `app-net` 10.20.0.0/24: two VMs on two hosts talk; a capture on the
   underlay shows only WireGuard UDP; a VM of another workspace cannot reach them. *Test:* sandbox with two hosts.
4. **Firewall (P1).** `db-fw` allows 5432 only from group `app`, 22 from the office CIDR, and egress only 443.
   *Test:* probe matrix with known-good controls.
5. **HTTPS load balancer (P1).** `web-lb` serves `shop.acme.com` (H06 domain, ACME) over three VMs with `GET /healthz`;
   one VM is killed under 200 req/s. *Test:* zero 5xx; the member leaves within 30 s.
6. **Public and floating IPv4 (P2).** A VM gets a public IPv4; a floating IPv4 moves to a VM on another host. *Test:*
   provider fake; move ≤ 60 s.
7. **TCP load balancer with PROXY protocol (P2).** Port 5432 over three VMs; the members see client addresses.
8. **VPN peer (P2).** A laptop's WireGuard key joins `app-net` and reaches a VM without a public address.

## 3. Decisions

### 3.1 Ownership

1. **Volumes and snapshots extend the `vms` plugin** (H31 decisions 35–36: same table, same agent `disk` module,
   same crypto-shred). **Networking is a new plugin `networks`** (schema `p_networks`, routes `/v1/networks/…`). They
   meet through `crates/contracts/vm` (`NicPlumbing`, H31 decision 45) and events; `networks` reaches hosts through
   H04's dispatcher (`net.apply`) and creates LB instances through `Machines` (H31 decision 49).
2. **Scope:** networks, firewalls, load balancers, addresses and volumes are workspace objects in one location
   (like servers), referenced by VMs; nothing spans locations in v1.

### 3.2 Block volumes

3. **Data volumes**: 1–16,384 GiB, thin LV + LUKS2 exactly like boot volumes (always encrypted), placed by the H31
   allocator on the host of the VM named in `--attach-to`, else the host with the most free pool; provisioned size
   counts against pool space (no overcommit). ≤ 8 data volumes per VM; one VM per volume.
4. **Attach/detach** hotplug through the VMM API (add disk / remove device) on a running VM, or at the next start.
   Attaching a volume that sits on another host moves it first (ciphertext copy, H31 decision 32; the console shows
   the copy estimate). Detaching from a running VM needs `--force` (the guest sees a removal; unmount first).
5. **Grow only**: online where the VMM supports disk resize, else at the next stop/start; the guest grows its file
   system (the docs give the command). IO limits follow the attached VM's family (H31 decision 22); a per-volume
   override may lower them.
6. **Durability, stated on every volume page:** RAID1 on the host (H31), no network replication in v1; snapshots live
   on the same host; off-host copies are snapshot archives (decision 11) driven by H15 policies.
7. **Delete** needs a detached volume; 7-day grace (restorable, unbilled), then crypto-shred. Snapshots outlive the
   volume until deleted.

### 3.3 Keys

8. **Volume keys wrap on the workspace's KMS key** (H34) through `crates/contracts/kms`: the 64-byte data key of each
   volume (boot and data) is wrapped by `alias/ever/volumes` of the workspace (created on first use) or by a key the
   workspace picks per volume, which creates a visible, revocable grant. `key_ref` records key and version. Without
   H34 the platform ring wraps (H31 decision 35). A disabled or revoked key stops the **next** open (start, attach,
   host reboot → `waiting-for-keys`); running VMs keep running (the key is already in the kernel).
9. **Rotation:** when the KMS key rotates, `volumes.rewrap` re-wraps every data key under the new version within 24 h
   without touching data; the ring → KMS migration is the same program. `volumes.rekey` (P2, explicit) re-encrypts a
   volume online to a new data key with LUKS2 re-encryption, at ≤ 100 MB/s per host.

### 3.4 Snapshots

10. **Thin snapshots** are instant and crash-consistent; `--consistent` pauses the VM through the VMM API around the
    snapshot (< 1 s, recorded). ≤ 32 per volume. **Restore** = a new volume from a snapshot (same host instant, other
    host = copy); **revert** = a stopped VM's volume replaced by a snapshot's content. Schedules are H15 policies.
11. **Archive** (`snapshots.archive`) writes a `workspace-export` archive (tar with `disk.raw` + `snapshot.json` →
    zstd → age to the workspace's backup recipient, spec 019) to an object-storage destination (H34 bucket or any
    `storage-s3` endpoint); data leaves the host only encrypted. `snapshots.import` restores an archive into a new
    volume on any host.
12. **Snapshot billing**: meter `SnapshotGibHours` on the snapshot's exclusive mapped extents in the thin pool,
    sampled hourly; archives are object storage (H34).

### 3.5 Private networks and the data path

13. **A network** = workspace + location + name + a private IPv4 CIDR (/16–/28; default a random free /24 inside
    10.0.0.0/8 not overlapping the workspace's other networks there) + a ULA IPv6 /64 (from a random workspace /48 in
    `fd00::/8`). `.1` is the gateway and resolver. Each workspace gets a `default` network per location on its first
    VM. ≤ 250 NICs per /24.
14. **NICs:** 1–4 per VM, one per network; the first also carries H31's public IPv6 /80. Addresses are static (no
    DHCP), written into the cloud-init `network-config`; a NIC added to a running VM is hotplugged and configured by
    the guest (docs) or at the next start.
15. **Routed L3 on each host:** one namespace per network present on the host (`cnet-<id8>`) routes between local VM
    namespaces (veth) and the tunnel; /32 and /128 routes per NIC; proxy ARP/NDP makes the gateway answer every
    on-link address; no L2 broadcast crosses hosts. MTU 1420 on private NICs.
16. **Connected networks (P2):** two non-overlapping networks of one workspace and location may be peered (routes both
    ways); each side's firewalls still apply.

### 3.6 Tunnels between hosts

17. **WireGuard per (network, host):** interface `wg-<id8>` in the network namespace; peers = the other hosts carrying
    that network; allowed IPs = the remote NICs' addresses; endpoints over the hosts' public IPv6 (IPv4 fallback) or a
    provider VLAN when configured (`underlay: vswitch`). **Traffic between hosts is always encrypted**, inside one data
    centre too; traffic inside one host never leaves the network namespace.
18. **Keys:** each host creates the private key of each network interface in the kernel (netlink); private keys never
    leave the host and are never written to disk; One receives public keys only. A pre-shared key per host pair and
    network (32 bytes, made by One, sealed, delivered as a `Secret`) adds a symmetric layer. Static keys and PSKs
    rotate every 30 days and on host reboot (a gap of about one handshake, < 1 s; documented); WireGuard's session
    keys roll every 2 minutes.
19. **Isolation:** networks never share an interface, namespace or key, so a compromised host exposes only networks
    with VMs on it. This mesh is separate from H26's node-pool mesh (another trust domain, other keys).
20. **`net.apply`** carries a host's full network state (networks present, local NICs, peers and endpoints, PSKs,
    routes, firewall rulesets, NAT, address routes, DNS records), generation-guarded (a stale one is refused); the
    agent applies it per namespace atomically (nftables tables replaced in one transaction).

### 3.7 IPv4 and addresses

21. **Egress NAT:** a NIC without a public IPv4 reaches IPv4 through SNAT to the host's primary IPv4 (or a per-location
    NAT address when configured). Outbound 25/tcp stays blocked (H31 decision 43) unless staff lift it per workspace.
22. **Public IPv4:** blocks routed to a host by its provider (`p_networks.ipv4_blocks`, recorded at onboarding or via
    H27's `route_address`); an address attached to a NIC = 1:1 NAT in the VM's namespace (DNAT in, SNAT out). Only VMs
    on that host can hold it; a moved VM keeps an address only if it is floating.
23. **Floating IPv4:** provider addresses moved by H27's `cloud` contract v2 — never the `provisioner` contract: `route_address(ip, server)` for dedicated failover addresses (Hetzner dedicated first) and
    `floating_ip_assign` for cloud floating IPs, to the target host's provider server; a move to another host calls the
    provider, then rewrites both hosts' NAT; within one host it is instant. A provider with neither call scopes
    floating addresses to one host. Reverse DNS goes through H27's provider call where offered. Floating IPv6 is
    not in v1; IPv6 stays free.
23a. **Published ranges:** the IPv4 blocks (`p_networks.ipv4_blocks`), per-location NAT addresses and the
    hosts' IPv6 prefixes of every platform location are published per location at `GET /v1/networks/egress-ranges`
    (public, no sign-in; `kind: vm`, beside H33's `kind: ci` runner ranges) from the first platform location on, so
    customers can allow-list them; a change is published 7 days before an address enters use. BYO locations' ranges are
    shown only to their workspace.

### 3.8 Firewalls

24. **Model:** a firewall is a list of rules; a NIC carries 0–5 firewalls. Rule = `direction in|out, action
    allow|deny, protocol tcp|udp|icmp|any, ports, peer CIDR | network | firewall group` (a group = every NIC carrying
    a named firewall). ≤ 100 rules per firewall. Deny rules are evaluated before allows; with any firewall attached,
    unmatched inbound is dropped and unmatched outbound follows the union of `out` rules (allow all when there are
    none). Ingress **and** egress, and intra-network traffic can be restricted.
25. **Defaults:** each network's `default` firewall allows inbound from the same network, 22/tcp and ICMP from
    anywhere, all outbound. Not overridable: anti-spoofing, the 25/tcp block, no access to host management addresses.
26. **Compilation:** one nftables table `inet ever_fw` per NIC in the VM namespace, stateful (established/related
    first), interval sets of `addr . port`; the table is replaced atomically; group membership changes reach every
    affected NIC within 5 s.

### 3.9 Load balancers

27. **An LB is 2 instances** (`burstable-2` VMs in the platform service workspace, `spread` placement group, H31 `Machines`;
    up to 8 with `--instances`) running the node agent and H06's `edge-caddy`: **L7** routes with everything H06 routes
    offer (ACME, custom domains, redirects, headers, basic auth, rate limits) and **L4** routes (TCP/UDP, optional
    PROXY protocol v2 to members). Members are VMs (by NIC on a private network the LB joins) or private addresses in
    the location. `networks` compiles the LB into H06's `edge.apply` state (via `crates/contracts/edge`).
28. **Addresses:** every instance has its public IPv6; an optional floating IPv4 is held by the active instance and
    moved (decision 23) when it fails 3 probes in 6 s. Generated name `<lb>-<ws4>.<location>.one-lb.ever.app` (self-host
    `ONE_NETWORKS_LB_ZONE`): AAAA of healthy instances, A of the floating address, TTL 30 s, written through H06's DNS
    providers; custom domains bind through H06.
29. **Health checks** per member and port: `http`/`https` (path, status 200–399) or `tcp`; interval 10 s, timeout
    5 s, healthy after 2, unhealthy after 3; run by each instance's agent (H05's checker); an unhealthy member leaves
    that instance's upstreams within one interval; the console aggregates member states.
30. **Balancing:** round robin (default), least connections, source hash; 30 s connection draining on member removal;
    a connect failure retries another member once (H06 decision 3).
31. **Billing:** an LB's instances bill their vCPU time to the workspace (`bill_to: workspace`, H31 decision 5) at the
    burstable rate — at cost, no LB surcharge.

### 3.10 Private DNS and VPN peers

32. **Private DNS:** each network namespace runs the agent's resolver (`hickory-server`, MIT/Apache-2.0) on the gateway
    addresses: `<vm>.<network>.internal` (A/AAAA), reverse zones and LB names; other names go to the location's
    resolvers. Records arrive with `net.apply`.
33. **VPN peers (P2):** a user adds a WireGuard public key to a network (≤ 20 per network) and gets an address plus a
    config naming a gateway host chosen by `networks` (moved to another host carrying the network if it fails);
    firewalls apply to peers like NICs.

### 3.11 Metering, quotas, surfaces

34. **Meters** (at cost, spec 001 D18): `VolumeGibHours` (H31) for data volumes, new `SnapshotGibHours`, `Ipv4Hours`
    (public and floating IPv4 per hour held) and `EgressBytes` (per NIC, nftables counters in the VM namespace, traffic
    leaving the location to non-private destinations) priced at the provider's cost (Q-H24-2; zero on unmetered bare
    metal until its included traffic is exceeded). Requests and packets are never charged.
35. **Quotas** (H24 slot; config defaults until then): volume GiB shared with `vms.volume_gib`, 50 snapshots, 10
    networks, 5 public IPv4, 20 firewalls, 5 LBs per workspace.
36. **Actions:** `volumes.create|attach|detach|grow|move|delete|restore|rewrap|rekey`,
    `snapshots.create|restore|revert|archive|import|delete`, `networks.create|update|delete|connect|disconnect`,
    `firewalls.create|update|delete|attach|detach`, `addresses.allocate|attach|detach|move|release|set_ptr`,
    `lbs.create|update|delete|add_member|remove_member`, `vpn_peers.create|delete`. Permissions: `vms:read|create|
    write|delete` for volumes and snapshots; `networks:read|write|delete`. Topics `vms:volumes` (`id, state, size_gib,
    vm_id, host_class`) and `networks` (`id, kind, name, state, updated_at`; member health for LBs).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/vms` | T4 | data volumes, snapshots, archives, rewrap/rekey programs, KMS wrapping |
| `crates/plugins/networks` | T4 | new: `p_networks`, IPAM, tunnels, firewalls, addresses, LBs, DNS, VPN peers, `NicPlumbing` provider |
| `crates/contracts/vm` | T1 | `NicConfig` gains firewall and DNS fields; volume attach types |
| `crates/contracts/node-proto` | T1 | `net.apply`, `volume.attach|detach|snapshot|revert|archive` |
| `crates/contracts/billing` | T1 | `SnapshotGibHours`, `Ipv4Hours`, `EgressBytes` |
| `crates/contracts/cloud` (H27) | T1 | used, not changed: `floating_ip_{ensure,assign,release}`, `route_address`, `set_ptr` (reverse DNS) |
| `crates/runner-agent` (agent) | — | `vnet` (network namespaces, WireGuard via netlink, NAT, firewalls, resolver), `disk` (hotplug, snapshots, archive) |
| `packages/plugins/networks` | — | networks, firewalls, addresses, LBs pages; VM page tabs for NICs and volumes |

## 5. CLI

`ever-one vm volume create|list|attach|detach|grow|move|rm|restore` and `ever-one vm snapshot create|list|restore|
revert|archive|import|rm` (under H31's `ever-one vm`, so they never read as H13's container `ever-one volumes`),
`ever-one network create|list|show|connect|rm`, `ever-one network firewall create|rule add|rule rm|attach|detach`
(VM firewalls; node firewalls are H30's `ever-one security firewall`), `ever-one ip allocate|attach|move|release|ptr`,
`ever-one lb create|show|member add|member rm|rm`, `ever-one vpn add|rm` (prints the peer config). `--json`; exit
codes 0/1/2.

## 6. Acceptance criteria

- **A-H32-1** Hotplug attach/detach on the sandbox; data survives a detach and an attach to a VM on another host
  (checksum).
- **A-H32-2** A planted guest marker is absent from the raw LV (control: present through the mapper); data keys are
  absent from host disk, logs and events; with H34, `key_ref` names the KMS key; a disabled key blocks the next open
  (control: an enabled key opens).
- **A-H32-3** After a KMS rotation, rewrap updates every data key within 24 h and no data block (ciphertext checksum
  of the LV unchanged).
- **A-H32-4** A 100 GiB snapshot completes in < 2 s; consistent mode pauses < 1 s; restore and revert match checksums;
  an archive passes `workspace-export` `verify` and imports into a new volume on another host.
- **A-H32-5** Two VMs on two hosts communicate on a private network; an underlay capture holds only WireGuard UDP
  (control: a planted plaintext marker is found on the veth inside the namespace); another workspace's VM cannot reach
  them (control: a same-network VM can).
- **A-H32-6** WireGuard private keys are never on host disk (scan) and never in `net.apply` results (only public
  keys); a rotation under traffic loses < 1 s.
- **A-H32-7** Firewall matrix (in/out, allow/deny, CIDR/network/group) with known-good controls; 1,000 recompiles
  under a probe never leave a NIC open.
- **A-H32-8** Egress NAT works; public IPv4 is 1:1 both ways; a floating IPv4 moves across hosts through the H27 fake
  in ≤ 60 s; 25/tcp out is blocked unless lifted.
- **A-H32-9** L7 LB: a member killed under 200 req/s → zero 5xx and removed within 30 s; ACME certificate on a custom
  domain through H06; L4 with PROXY v2 passes the client address.
- **A-H32-10** Killing the active LB instance moves the floating IPv4 and resumes traffic within 30 s; AAAA records
  drop the dead instance within 60 s.
- **A-H32-11** `<vm>.<network>.internal` resolves inside the network and not outside it.
- **A-H32-12** Snapshot, IPv4 and egress meters are exact on the fake clock; LB instances bill as VM time.
- **A-H32-13** A stale `net.apply` is refused; applying the same state twice changes nothing.
- **A-H32-14** A VPN peer reaches a private VM; a firewall rule applies to it (control: rule removed → blocked).
- **A-H32-15** Every action is reachable on REST, CLI, MCP and console; topics carry only allow-listed fields.

## 8. Not in this spec

Network-replicated volumes; cross-location networks and peering; floating IPv6; site-to-site IPsec with customer
routers; DDoS scrubbing and host firewalls (H30); backup policies (H15); the KMS itself (H34); container networks
(H05, H26); a CSI driver exposing these volumes to clusters on VMs (H28); lazily fetched volumes (H31 Q-H31-2);
pre-issued certificate pools (H06 issues on demand); private links into managed services; global load balancing; a
WAF.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H32-1 | Tunnel technology | WireGuard per (network, host), keys made in the host kernel. |
| Q-H32-2 | Form of a load balancer | Two edge instances per LB (L7, UDP, PROXY, custom domains); they bill at cost as burstable VMs. |
| Q-H32-3 | Generated LB zone | `<lb>-<ws4>.<location>.one-lb.ever.app`; user content stays off `ever.co`. |
| Q-H32-4 | Egress price | Provider cost passed through; zero within a host's included traffic. |
| Q-H32-5 | Outbound SMTP | Blocked; staff lift it per workspace after review. |
| Q-H32-6 | SSH in the default firewall | Open: 22/tcp from anywhere; users may remove it. |
| Q-H32-7 | Replication of volumes across hosts | Not in v1: RAID1 plus encrypted archives (H15). |
| Q-H32-8 | Private NIC MTU | 1420. |
| Q-H32-9 | IPv4 price | The provider's monthly price per address, per hour held, at cost. |
| Q-H32-10 | Quotas | As decision 35 says. |
| Q-H32-11 | Detaching while the VM runs | Allowed with `--force` only. |

## 10. Constitution check

I (`networks` is a plugin; `vms` extended; they meet through `crates/contracts/vm`; KMS, edge and provider routing
through contracts with fakes) ✓ · II (WireGuard and nftables are kernel features configured over netlink or the
distribution CLI; `hickory-server` MIT/Apache; Caddy Apache-2.0 operated) ✓ · III (keys wrapped, never on host disk;
WireGuard private keys never leave the host; archives encrypted) ✓ · IV (allow-listed topics) ✓ · V (rule recompiles
≤ 5 s; snapshot timings) ✓ · VI ✓ · VII (probe matrices with controls; planted secrets) ✓ · VIII (optional plugins) ✓ ·
IX ✓ · XII ✓ · XIII (D-H0) ✓.
