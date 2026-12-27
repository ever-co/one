# Spec H31: Virtual machines — bare-metal VM hosts, the VMM, the allocator, VM lifecycle

**Parents:** [H01](../022-resource-model/spec.md) (kind `vm`), [H02](../023-durable-programs/spec.md),
[H03](../024-compute-targets/spec.md) (target kind `vm-host`, conformance), [H04](../025-node-agent/spec.md) (decision
1: static binary + systemd for VM hosts; bootstrap; node CA; update waves), [architecture](../hosting/01-target-architecture.md)
§5.4 and §13.

---

## 1. What this adds

H31 turns a bare-metal server (Hetzner dedicated, another bare-metal provider, a home-lab box) into a **VM host** and
offers it as VMs billed by time. It is the infrastructure-cloud layer under H32 (networks, volumes), H33 (CI
runners), H34 (object storage) and H28 (cluster nodes). Workloads run on Ever's cloud, on the workspace's own attached
servers, or both: a workspace may attach its own metal and run its own VM cloud.

| Piece | Where |
|---|---|
| **Host mode of the node agent**: discovery, preparation, health, host lifecycle | new plugin `vms` (`p_vms.hosts`, programs `vmhosts.*`); agent modules `host`, `vmm`, `disk`, `vnet`, `seed`, `serial` |
| **The VMM**: Cloud Hypervisor (Apache-2.0/BSD-3-Clause, Rust), one process per VM with its own uid, netns, slice, cpuset, hugepages | agent `vmm` |
| **The machine catalogue**: locations, families, sizes, rates | `p_vms.locations`, `p_vms.families` |
| **The allocator**: SQL filter, transparent scoring, CPU pinning under row locks, recorded reports | `vms` `alloc`; `p_vms.host_cpus` |
| **VM lifecycle**: create, start, stop, release, restart, resize, rebuild, move, delete, restore | kind `vm` (H01); program `vms.converge` |
| **Encrypted boot volumes** (LUKS2 on LVM thin; key never on host disk); H32 adds data volumes and snapshots | `p_vms.volumes` (kind `boot`), agent `disk` |
| **Images**: spec 020's catalogue gains VM families; custom images captured from VMs | `ImageCatalogue` slot in `crates/contracts/provisioner`; `p_vms.custom_images` |
| **SSH keys and cloud-init** (NoCloud seed built in tmpfs) | `p_vms.ssh_keys`, agent `seed` |
| **Serial console** (interactive) and serial log; **VM metrics** | H18 session seam (kind `vm-serial`); H16 store |
| **VM network minimum**: netns, tap, anti-spoofing, a public IPv6 /80 per VM (H32 does the rest) | agent `vnet` |
| **Pools of pre-booted VMs**, the **service workspace**, the `vm` contract for other plugins | `p_vms.pools`; `crates/contracts/vm` |
| **Billing by time**: vCPU-minutes per family, volume GiB-hours | meters `VmVcpuMinutes`, `VolumeGibHours` |

## 2. User scenarios

1. **Onboard a dedicated server as a VM host (P1).** Staff (platform location `de-fsn-1`) or a workspace admin (BYO)
   attaches `root@203.0.113.20` in host mode; One validates KVM, cores, memory, the pool device and the IPv6 /64,
   prepares the host, reboots it, boots a smoke VM and marks it `accepting`. *Test:* `vmhost-sandbox` (nested KVM in
   the KVM CI tier) end to end; each refusal on a fixture.
2. **A VM in under a minute (P1).** `ever-one vm create web-1 --location de-fsn-1 --size standard-2 --image
   ubuntu-24.04 --ssh-key laptop`; the VM is `running` with an IPv6 address and SSH works. *Test:* p95 ≤ 60 s.
3. **Stop, release, start (P1).** `stop` keeps cores reserved (billed); `stop --release` frees them (only the disk is
   billed); `start` re-allocates on the same host or cold-moves the disk when it is full. *Test:* spans per state;
   disk checksum after a forced move.
4. **SSH is broken; the serial console is not (P1).** A user with `vms:console` fixes `sshd_config` from the browser.
   *Test:* console e2e with SSH disabled in the guest.
5. **Resize (P2).** `standard-2` → `standard-8`, disk 40 → 100 GiB, data intact. *Test:* checksum.
6. **Patch day (P2).** Staff `patch` a host: its VMs move cold inside their maintenance windows, the host reboots and
   returns to `accepting`. *Test:* sandbox with three hosts.
7. **No capacity (P2).** A create in a full location waits; staff get one event after 10 minutes; the VM starts when
   room appears. *Test:* fake hosts.
8. **A VM joins as a node (P2).** `--join-as-node` puts a single-use H04 enrollment token in cloud-init; the VM becomes
   a `node` target, so containers get VM isolation. *Test:* sandbox VM enrolls.

## 3. Decisions

### 3.1 Ownership and scope

1. **A new plugin `vms`** (schema `p_vms`, routes `/v1/vms/…`) owns hosts, catalogue, allocator, VMs, boot volumes,
   custom images, SSH keys, pools and VM billing. It depends on no plugin: it reaches agents through H04's command
   dispatcher slot (`crates/contracts/node-proto`), registers kind `vm` (H01) and the `vm-host` adapter (H03), and
   offers `crates/contracts/vm` (decision 49) to H32, H33, H34 and H28.
2. **A VM is a resource of kind `vm`** in a project environment. Its `compile` yields a `Workload` with no processes and
   a new optional `machine: MachineSpec` member (family, size, image, boot disk, NICs, key ids, user-data reference,
   placement group, maintenance window), added to `crates/contracts/deploy::workload` (additive, hashed). The
   lifecycle is the reconcile program `vms.converge` (H02 decision 11), not `deployments.rollout`; each generation
   writes a release row for history; rollback is not offered (H32 snapshot restore is the undo).
3. **A `vm-host` target is one capacity pool per (owner scope, location)**, not one host: placement names the location
   and the allocator picks the host. Platform targets are offered by `target_offers` (H03 decision 6); a workspace's
   own hosts in a location form its own target. This refines H03 decision 4's description of `vm-host`.
4. **Platform VM hosts are rented bare metal only** (architecture §13): never fleet-cluster nodes, never the machines
   that run Ever's own services. VMs on a BYO host are not billed per vCPU; the host bills as a server under management
   (spec 001 D18: $3/server/month, `ByoServerMinutes`).
5. **The platform service workspace** (H27 decision 5, `ONE_PLATFORM_WORKSPACE`, staff only) holds machines made
   **for** managed services (H32 load-balancer instances, H33 runner VMs, H28 cluster nodes). Each records `serves
   (workspace_id, subject)` and `bill_to` (`none` when the consuming service meters its own time, as H33 does).

### 3.2 VM hosts

6. **Onboarding is H04's bootstrap with `mode: vm-host`**: SSH once, the agent as a static binary under systemd, running
   as root. The server row gains `role = 'vm-host'`; `p_vms.hosts` holds host state keyed by server id. Provider
   operations (power, failover addresses, reverse DNS) come from H27 when the host has a provider record. A platform
   host is installed by H27's `servers.reinstall` with a **`vm-host` profile**: Ubuntu 24.04, a 64 GiB root on RAID1,
   and the rest of both disks as one unformatted RAID1 partition for the VM pool (H27 decision 27a; its `default`
   profile uses whole disks and also offers Debian 12, whose kernel is too old here; Q-H31-14).
7. **Requirements** (each refusal names a fix): x86_64 with VT-x/AMD-V or aarch64, `/dev/kvm` free of other
   hypervisors; Ubuntu 24.04/26.04 LTS or Debian 13, kernel ≥ 6.8, cgroups v2; ≥ 8 physical cores; ≥ 64 GiB RAM; a
   free device or partition ≥ 400 GiB for the VM pool (never the root file system); a routed or on-link IPv6 /64;
   time sync; IOMMU on for GPU hosts. BYO hosts may use a file-backed pool with a warning; platform hosts may not.
8. **Discovery** (`host.facts`) records sockets, cores, SMT siblings and NUMA node per logical CPU
   (`p_vms.host_cpus`), memory, block devices, PCI devices (GPUs with IOMMU groups), the uplink and the IPv6 prefix,
   routed or on-link (an NDP proxy is set up for on-link prefixes).
9. **Host reserve:** the first 2 physical cores of each NUMA node (with siblings) and 4 GiB + 3 % of RAM stay with the
   host; dm-crypt and unbound-workqueue CPU masks are pinned to them, so encryption never runs on a VM's cores. The
   rest of RAM becomes 1 GiB hugepages at boot.
10. **Preparation** (`vmhosts.prepare`): `validate` → `confirm` (NeedsHuman; wiping the pool device needs its path
    typed back) → `install_packages` (distribution `cryptsetup`, `lvm2`, `nftables`, `iproute2`, `mdadm`) →
    `install_bundle` (decision 19) → `kernel_params` → `storage_pool` (VG `ever-vm` with one thin pool, on an md
    RAID1 when two equal devices are chosen — the default on hosts with two equal NVMe) → `network` (forwarding, NDP
    proxy) → `reboot` (boot id must change) → `verify` (hugepages, KVM, pool, a smoke VM boots and is destroyed) →
    `accepting`. VM data survives a disk failure, not a host loss (stated in console and docs; H15/H32 copy off-host).
11. **Host states** `onboarding`, `preparing`, `accepting`, `draining`, `maintenance`, `unavailable`, `unreachable`,
    `retiring`, `retired`. The reconciler `vmhosts.lifecycle` accepts signals `drain`, `accept`, `reboot`, `patch`
    (cold-move VMs inside their windows, reboot, return), `hardware_reset` (H27), `retire` (refused while a VM or
    volume remains), `checkup`; staff signal platform hosts, the workspace admin signals BYO hosts.
12. **Health** every 30 s: NVMe/SMART critical warnings, md degradation, kernel-log I/O errors, thin pool use (warn 80
    %, stop accepting 90 %), clock offset > 500 ms, DNS and HTTPS egress over IPv4 and IPv6, hugepage accounting,
    `/dev/kvm`. A state changes only after **5 identical readings spanning ≥ 60 s**. `unavailable` stops allocations and
    notifies (event `vmhost.unavailable`, H17; `vmhost.available` resolves it); a health change never touches VMs. No
    heartbeat for 90 s → `unreachable` (H03 decision 8).
13. **Dedicated hosts** (`dedicated_workspace_id`, staff) serve one workspace only; **`score_offset`** per host steers
    the allocator; staff may move a host between locations of one site.

### 3.3 The VMM and isolation

14. **One Cloud Hypervisor process per VM** in unit `ever-vm@<id>.service`: its own uid (range 2,000,000–2,099,999,
    reused only after the VM is gone), its own netns, a cgroup v2 slice with `AllowedCPUs` = the pinned cpuset and
    `MemoryMax`, guest memory from 1 GiB hugepages in a per-VM `hugetlbfs` mount owned by that uid, access only to
    `/dev/kvm`, its tap and its dm devices. Empty capability set, `NoNewPrivileges`, `ProtectSystem=strict`; the
    VMM's seccomp filters and Landlock on.
15. **Configuration** is generated by the agent into a per-VM argument file (no secrets); runtime changes (H32 disk
    hotplug, snapshot pauses) go through the VMM API socket (root and the VM uid only). Serial goes to a socket
    (decision 46); the virtio console is off.
16. **Topology matches pinning:** dedicated families get whole physical cores and a guest topology of 2 threads per
    core; vCPUs never share a physical core with another VM or with reserved cores. **No overcommit** of dedicated
    cores, memory or pool space; only the burstable slice is shared (decision 21).
17. **Firmware:** a Rust EFI firmware for Linux cloud images (default), the VMM's EDK2 build where full UEFI is needed;
    both pinned by SHA-256.
18. **GPU** hosts pass whole devices (VFIO, IOMMU group owned by the VM uid); GPU families exist only there.
18a. **One GPU inventory:** a host's GPUs are H04 node facts (PCI address, IOMMU group, NUMA node) recorded
    once; the allocator reserves a device for a VM in that inventory, and while a VM holds it the device is withdrawn
    from the node's `gpu` capability (H05), so containers and VMs never share a device. Partitioned GPUs (mediated
    devices, hardware partitions) are later; they would be further rows of the same inventory.
19. **Host bundle** = agent + VMM + firmware versions, signed with spec 020's pipeline key, pinned by SHA-256 in
    `p_vms.host_bundles`. Rollout per location in H04's waves with a **canary**: one host installs it and boots a smoke
    VM, 30 minutes of watch, then 10 %, then the rest; a failed smoke VM halts the rollout. Running VMs keep their VMM
    binary until restarted; staff may schedule "restart into the new VMM" inside each VM's maintenance window.

### 3.4 Locations, families, sizes

20. **Locations** `<country>-<site>-<n>` (e.g. `de-fsn-1`) with provider, display name, `visible`, and `workspace_id`
    for BYO locations. **Families** per location and architecture: `standard` (dedicated cores, 4 GiB/vCPU; sizes 2,
    4, 8, 16, 32), `memory` (dedicated, 8 GiB/vCPU; 2–32), `burstable` (shared, 2 GiB/vCPU; 1, 2). Names
    `<family>-<vcpus>`, `-arm` for aarch64.
21. **Burstable:** a slice of 8 cores per host shared by burstable VMs; each vCPU gets a 50 % baseline quota and a
    burst budget (`cpu.max.burst`) of 100 % for up to 60 s.
22. **IO limits** per volume (`io.max` on the dm device): standard and memory 250 MB/s and 20,000 IOPS per 2 vCPU (cap
    2 GB/s, 160,000 IOPS); burstable 50 MB/s and 3,000 IOPS per vCPU. **Boot disk** 20–2,048 GiB, default 40; grows,
    never shrinks.

### 3.5 The allocator

23. **Candidates**: one SQL query over the location's hosts: `accepting`, architecture, family allowed, free whole
    cores (or burstable room), hugepages, pool space (provisioned sizes, no overcommit), GPUs, host bundle ≥ the
    image's minimum, the dedicated-host rule, exclusions (placement group, `--avoid-host`).
24. **Score** (lower is better), from utilisation *after* placing: `|0.70 − mean(u_cpu, u_mem, u_disk)| + (max − min
    of the three) + 0.5 × in-flight allocations + 0.3 if the image is not cached + 5 if a GPU host would serve a
    non-GPU VM + 10 if the location preference is unmet + score_offset + jitter ∈ [0, 0.05]`. The best 5 are tried in
    order; a try locks the host row and the chosen `host_cpus` rows `FOR UPDATE SKIP LOCKED` and writes the allocation
    in that transaction. `CHECK` constraints keep `used ≤ total` for cores, hugepages and pool space.
25. **CPU set choice:** whole cores with free siblings, one NUMA node when it fits, the GPU's NUMA node for GPU VMs.
26. **Placement groups** (user-facing): `spread` (members on distinct hosts, max 8) and `spread-soft` (+2 per
    co-located member).
27. **Every allocation writes a report** (candidates and scores, rejections counted per reason, chosen host, time),
    shown to staff and, without host identities, to the user.
28. **No room:** the VM waits in `waiting-for-capacity` (back-off 5 → 60 s); after 10 minutes one event
    `vms.capacity_short {location, family, arch, queued}` reaches staff (H17), resolved when the queue drains.

### 3.6 Lifecycle

29. **States:** `pending`, `waiting-for-capacity`, `allocating`, `provisioning`, `booting`, `running`, `stopping`,
    `stopped` (allocation kept), `released` (allocation freed, disk kept), `starting`, `resizing`, `moving`,
    `rebuilding`, `waiting-for-keys`, `deleting`, `failed` (with reason).
30. **Create** (`vms.converge`): gate and quota (decision 52) → allocate → `image.ensure` → boot volume (decision 35)
    → seed → start the unit → `booting` until the serial port prints `EVER_BOOT_OK <instance-id>` (cloud-init
    `final_message`) → `running`. No marker in 5 minutes → `failed {boot_timeout}` with the last 50 serial lines; a
    known kernel-panic pattern on the serial port retries once on another host.
31. **Stop** = ACPI power button, kill after 60 s; `--release` also frees cores and hugepages; **start** of a released
    VM re-allocates on its host, else moves it (decision 32). **Resize** = stop → re-allocate (same host, else move) →
    grow → start. **Rebuild** = a new boot volume from an image, same addresses, old volume shredded on success.
    **Delete** stops the VM (billing ends) and keeps the volume, unbilled and restorable as `released`, for H01's 7-day
    grace, then shreds it; it needs an export (a custom image, decision 40) or a recorded `--no-export`. A VM marked
    `protected` refuses delete, rebuild and release until the flag is cleared.
32. **Cold move** (`vms.move`; also `patch` and full-host starts): stop → allocate on the target → stream the volume's
    **ciphertext** host to host (only the thin pool's mapped extents) over TLS with node certificates (H04 node CA) →
    start → keep the source until the VM has run 24 h, then shred it.
33. **Maintenance windows** per VM: H01's `MaintenanceWindow` (decision 28; `minutes` 120–480; default none = any
    time with 24 h notice). Platform-initiated disruption (patch, VMM restart, moves) waits for the window through
    H02's window gate (decision 9a; ≤ 14 days), announced 24 h ahead (H17); staff `--emergency` skips it with H02's
    audited `wake`.
34. **Host reboot recovery:** the agent recreates each VM's namespace, tap, slice and hugepage mount from its local
    desired state, fetches disk keys from One and starts VMs whose desired state is `running`. With the link down they
    wait in `waiting-for-keys`. An agent restart alone needs no keys (dm mappings stay open in the kernel).

### 3.7 Boot volumes

35. **Every boot volume is encrypted:** thin LV `vol-<id>`, LUKS2 `aes-xts-plain64`, 512-bit key. The data key is 64
    random bytes made by `vms`, sealed with the platform ring (`Sealing`, AAD `vms:volume:<workspace>:<volume>`; a
    `sealed_columns` entry, so `ever-one reseal` re-wraps it), and sent only inside the command that opens the volume
    as a zeroized secret field: piped to `cryptsetup` on stdin, never on disk, in logs, events or the agent's
    `desired.json`. H32 moves the wrapping onto the workspace's KMS key (H34). Discards pass through (Q-H31-2).
36. The image is written **sparsely** (all-zero 1 MiB blocks skipped), the volume grows to its size, cloud-init grows
    the file system. **Crypto-shred** = delete the sealed key, erase the LUKS header, discard, remove the LV; a shred
    that cannot finish stays `deleting` and pages after 1 hour.

### 3.8 Images

37. **Distribution images reuse spec 020's catalogue** through a new `ImageCatalogue` slot in
    `crates/contracts/provisioner` (filled by spec 020's `provisioner::images`): families `vm-ubuntu-24.04`,
    `vm-ubuntu-26.04`, `vm-debian-12`, `vm-debian-13`, `vm-almalinux-9`, `vm-almalinux-10` (x86_64 and aarch64), format
    `raw.zst`, a signed OCI artefact `ghcr.io/ever-co/vm-images/<family>@sha256:…` built from the upstream cloud images
    after checking their published checksums. Channels, promotion and **acceptance before selection** are spec 020's;
    acceptance on a location = boot, cloud-init done, key login, marker within 60 s.
38. **Without the provisioner plugin** (self-host), `vms.images.static` (family → URL + SHA-256) is the second source.
39. **Host cache:** a public image is fetched once per host by digest, verified, and kept as a read-only thin LV; the
    allocator prefers hosts that have it; caches unused for 30 days are dropped.
40. **Custom images:** `capture` a stopped VM's boot volume (≤ 256 GiB) into a `workspace-export` archive (tar with
    `disk.raw` + `image.json` → zstd → age; spec 019) in the image store (an H34 bucket in the service workspace; a
    configured `storage-s3` endpoint before H34); an age identity per version, sealed with the ring; versions
    `name@latest` / `name@<n>`. `import` takes an https URL to `raw` or `raw.zst` via `outbound::public`. A VM from a
    custom image decrypts the archive straight into its encrypted volume: **private images are never cached decrypted
    on a host.**

### 3.9 SSH keys and cloud-init

41. **SSH public keys** (`p_vms.ssh_keys`, workspace-shared or personal; Ed25519, ECDSA P-256, RSA ≥ 3,072) are injected
    at create and rebuild only (no guest agent); afterwards the user owns `authorized_keys`, and the console says so.
42. **The NoCloud seed** (`CIDATA` vfat built by the agent in tmpfs, rebuilt at every start from data One sends):
    `meta-data` (instance-id = VM id + rebuild counter), `network-config` v2 (static, decision 44 or H32), and
    `user-data` = Ever's cloud-config (user `ever`, passwordless sudo, locked password, `ssh_pwauth: false`, root login
    off, the boot marker) merged with the user's script or cloud-config (≤ 64 KiB, sealed at rest, never returned —
    only its SHA-256). `--join-as-node` adds a single-use H04 enrollment token (15-minute life).

### 3.10 The VM network minimum

43. **Per-VM plumbing:** netns `cvm-<id8>`, a veth pair to the host, a tap owned by the VM uid, anti-spoofing in the
    namespace (frames whose source MAC or IP is not the VM's dropped; router advertisements and DHCP-server packets
    from the guest dropped) and a baseline ruleset until H32 firewalls replace it: inbound established, ICMPv6,
    22/tcp; outbound all except 25/tcp and the host's own addresses.
44. **IPv6 first:** the host's /64 is split into /80s; each VM gets one (`<p80>::2/80`, gateway `fe80::1`), public and
    free. Without H32, VMs are IPv6-only (H32 adds private networks, IPv4 NAT and public IPv4); H33 needs H32.
45. The NIC shape comes from the `NicPlumbing` slot (filled by H32's `networks`); empty slot → decisions 43–44.

### 3.11 Serial console and metrics

46. **Serial:** the VMM writes the serial port to a socket; the agent stays attached, keeps a 1 MiB rotating log and a
    64 KiB scrollback per VM, and serves sessions through H18's terminal session seam (kind `vm-serial`; the agent
    dials the session's relay as for every terminal, H18 decision 4; console channel rules: ordered, lossless,
    bounded, never the outbox). Input needs `vms:console`; one writer at a time;
    sessions audited. `GET /v1/vms/{id}/serial-log` (≤ 1 MiB) needs `vms:console` (boot output may hold secrets).
47. **Metrics** every 15 s per VM (CPU use and throttling from the slice, dm read/write bytes and ops, tap rx/tx
    bytes, packets, drops; memory as configured — no guest agent) and per host (utilisation, pool use, hugepages),
    sent as H04 `metrics` frames to H16's store as series `vm_*`, `vmhost_*`.

### 3.12 Pools and the `vm` contract

48. **Pools** (`p_vms.pools`, service workspace only): `(location, family, size, image, boot_gib, min, max, target)`;
    `target` set by staff or by 30-minute EWMA demand. `vms.pool` keeps `target` VMs booted and waiting; `take(pool,
    serves)` hands one out atomically (`FOR UPDATE SKIP LOCKED LIMIT 1`). A pooled VM bills nobody until taken and is
    destroyed, never reused, after release.
49. **`crates/contracts/vm`** (T1): `Machines` slot (`create`, `take`, `destroy`, `status`, `wait_running`,
    `serial_tail`), `NicPlumbing` slot, `MachineSpec` and state types.

### 3.13 Billing, quotas, surfaces

50. **Meters** (added to `crates/contracts/billing`): `VmVcpuMinutes` (`vm_vcpu_minutes`, priced per family and
    location by a `Rate` with `active_from` in `p_vms.families`, so a price change never rewrites history) and
    `VolumeGibHours` (`volume_gib_hours`, provisioned size; H32 reuses it). vCPU time accrues in `running`, `stopped`
    and move/resize states; `released` VMs accrue volume time only; nothing accrues during the delete grace.
51. **Billing spans:** each state interval is a `tstzrange` row (an exclusion constraint forbids overlaps per subject
    and meter); an hourly job emits one `UsageEvent` per span-hour (id `vm:<span>:<hour>`), deduplicated by billing.
    Rates are **at cost** (spec 001 D18): staff set them from the host's monthly price ÷ sellable vCPUs ÷ 43,800 minutes
    (Q-H31-4); H24 publishes them in the catalogue.
52. **Gate and quotas:** new `GatedWork::VmCreate` (standing + plan); quota keys `vms.vcpus` (16 new, 64 after a paid
    invoice), `vms.count` (25), `vms.volume_gib` (2,048), checked at create, resize and start of a released VM through
    H24's quota slot (plugin config defaults without H24). A spend-cap pause blocks creates and starts, never stops a
    running VM (rules R34 and R152).
53. **Actions** (four surfaces): `vms.create|update|start|stop|restart|resize|rebuild|move|delete|restore|capture`,
    `vms.keys.create|delete`, `vms.images.list|import|delete`, `vms.console.open`, `vmhosts.attach|prepare|drain|
    accept|reboot|patch|reset|retire|set_offset|dedicate`, `vms.pools.*` (staff), `vms.rates.set` (staff
    `admin:billing`). Permissions `vms:read|create|write|delete|console|hosts`. Topics `vms` (`id, name, state,
    location, size, ipv6, generation, updated_at`) and `vm-hosts` (staff or BYO owner: `id, state, health,
    utilisation`).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/vms` | T4 | new: `p_vms`, allocator, programs, actions, routes, topics, schedules, `vm` kind, `vm-host` adapter |
| `crates/contracts/vm` | T1 | new: `Machines`, `NicPlumbing`, `MachineSpec`, states |
| `crates/contracts/deploy` | T1 | `workload::MachineSpec` member (optional) |
| `crates/contracts/node-proto` | T1 | host-mode commands (plan §3) |
| `crates/contracts/provisioner` | T1 | `ImageCatalogue` slot |
| `crates/contracts/billing` | T1 | meters `VmVcpuMinutes`, `VolumeGibHours`; `GatedWork::VmCreate` |
| `crates/plugins/provisioner` | T4 | fills `ImageCatalogue` from `provisioner::images` |
| `crates/runner-agent` (agent) | — | host-mode modules `host`, `vmm`, `disk`, `vnet`, `seed`, `serial`, `task`, `move` |
| `packages/plugins/vms` | — | VM list/create/detail (serial tab), keys, images, BYO hosts; staff hosts board |
| `tools/vmhost-sandbox` | — | nested-KVM host image for the KVM CI tier |

## 5. CLI

`ever-one vm list|create|show|start|stop [--release]|restart|resize|rebuild|move|delete|restore|capture|ssh|console|
serial-log`, `ever-one vm keys add|list|rm`, `ever-one vm images list|import|rm`, `ever-one vm hosts
attach|list|show|drain|accept|reboot|patch|retire`. `vm ssh <name>` resolves address and user and execs the local
`ssh` with exactly that argv. `--json` everywhere; exit codes 0/1/2.

## 6. Acceptance criteria

- **A-H31-1** Onboarding on `vmhost-sandbox` reaches `accepting` after reboot and a smoke VM; each requirement of
  decision 7 is refused on a fixture, with a passing host as control.
- **A-H31-2** Create → `running` p95 ≤ 60 s over 20 creates (standard-2, image cached); boot detected by the marker.
- **A-H31-3** Every VMM runs under its own uid, netns and slice; cpusets are disjoint across VMs and from reserved
  cores, with no shared SMT siblings for dedicated families; a forced overlap (control) is detected.
- **A-H31-4** 200 concurrent creates never overcommit cores, hugepages or pool space (constraints + post-check); each
  allocation has a report; score-function vectors pass; `score_offset` breaks a tie.
- **A-H31-5** A full location queues creates, emits `vms.capacity_short` once after 10 min, starts them when room frees.
- **A-H31-6** A marker written in the guest is absent from the raw LV and present through the mapper (control); the
  data key is absent from host disk, logs and events (planted-key controls).
- **A-H31-7** After a host reboot running VMs return with the link up; with it down they wait in `waiting-for-keys`
  and start when it returns.
- **A-H31-8** Spans are exact to the minute per state; release stops vCPU accrual; a released VM started on a full
  host moves cold with an identical disk checksum; BYO-host VMs emit no VM usage.
- **A-H31-9** Resize keeps data; rebuild keeps addresses; the replaced volume is shredded.
- **A-H31-10** The serial console works with SSH disabled; only `vms:console`; a second writer is read-only; sessions
  are audited; the serial-log endpoint is bounded.
- **A-H31-11** Keys injected, password login off, the user script ran once across reboots; user-data is never
  returned and never on host disk outside tmpfs.
- **A-H31-12** The VM answers on its /80; a spoofed source is dropped (control: the real source passes); 25/tcp out
  is blocked.
- **A-H31-13** Only accepted stable images are selectable; a digest mismatch is refused on the host; a captured image
  boots a new VM; a private image is never written decrypted to host disk (scan).
- **A-H31-14** Drain stops allocations; patch moves VMs inside their windows and reboots; retire is refused while VMs
  exist; health debounce holds under injected flapping.
- **A-H31-15** The `vm-host` adapter passes the applicable `compute-conformance` scenarios: create, update (resize),
  destroy leaves nothing (orphan scan of LVs, units, namespaces, uids), idempotency, unreachable → paused, logs
  (serial), exec (console), metrics, export (image archive).
- **A-H31-16** `take` is atomic under 50 concurrent takers; pools refill to target; untaken pool VMs bill nobody.
- **A-H31-17** A failing canary smoke VM halts a bundle rollout; a bad signature refuses the install.
- **A-H31-18** Every action is reachable on REST, CLI, MCP and console; topics carry only allow-listed fields.

## 8. Not in this spec

Data volumes, snapshots, private networks, IPv4, firewalls, load balancers, floating IPs (H32); KMS and object storage
(H34); CI runners (H33); cluster nodes on VMs (H28); OS install, power and provider addresses (H27); host firewall
policy and SSH hardening (H30); metrics store and alerts (H16); session recording (H18); price pages and plan quotas
(H24); live migration; GPU partitions across NVSwitch fabrics; Windows guests; nested virtualisation in guests; VMs
created through cloud providers' APIs (servers, H27).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H31-1 | VMM | Cloud Hypervisor only; no GPL VMM in the product path. |
| Q-H31-2 | Block backend | Dm-crypt on LVM thin in v1; the volume row carries `backend`, so a Rust vhost-user backend (lazy image fetch, live moves) can be added; discards on (the host operator can see which blocks are used). |
| Q-H31-3 | Hosts with two equal disks | RAID1 (half the capacity, survives a disk loss). |
| Q-H31-4 | The cost "at cost" means | The provider's monthly price ÷ sellable vCPUs ÷ 43,800 min per family; no power or staff time. |
| Q-H31-5 | Stopped (not released) VMs | Billed (cores stay reserved); `--release` stops vCPU billing. |
| Q-H31-6 | Running VMs under a spend-cap pause | They keep running; the pause blocks creates and starts. |
| Q-H31-7 | Where platform hosts come from | Rented bare metal only. |
| Q-H31-8 | Addresses of VMs without H32 | IPv6 only. |
| Q-H31-9 | SSH keys after create | Injected at create/rebuild only. |
| Q-H31-10 | Quotas | 16 vCPU new / 64 after a paid invoice; 25 VMs; 2,048 GiB. |
| Q-H31-11 | Initial image families | The six of decision 37, both architectures. |
| Q-H31-12 | Delete grace | 7 days, unbilled, restorable; export or `--no-export` required. |
| Q-H31-13 | Plans that may attach BYO VM hosts | Plans with `byo_clouds`; the host bills as a BYO server. |
| Q-H31-14 | H27's reinstall layout for VM hosts | A `vm-host` profile: Ubuntu 24.04, 64 GiB RAID1 root, the remainder as an unformatted RAID1 partition for the pool. |

## 10. Constitution check

I (one plugin + contracts; image source, machine consumers and NIC shape behind slots with fakes) ✓ · II (the VMM
and firmware are operated binaries, Apache-2.0/BSD; `cryptsetup`, `lvm2`, `nftables`, `mdadm` are distribution
programs invoked, never linked; linked crates MIT/Apache) ✓ · III (disk keys sealed, never on host disk; export before
destroy; removing the agent leaves BYO VMs running) ✓ · IV (allow-listed topics; serial over the console channel) ✓ ·
V (create p95 budget) ✓ · VI ✓ · VII (sandbox e2e; planted-secret controls) ✓ · VIII (optional plugin) ✓ · IX ✓ ·
XII ✓ · XIII (D-H0) ✓.
