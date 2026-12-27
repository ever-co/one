# Plan H31: virtual machines

Spec: [spec.md](spec.md). Constitution check: spec §10. Needs H01–H04, H16, H18 and spec 020's image catalogue
(`provisioner::images`) for the catalogue source; the static source (spec decision 38) covers the gap in tests.

## 1. Data model (`p_vms`, migrations owned by the `vms` plugin)

```sql
CREATE TABLE p_vms.locations (id TEXT PRIMARY KEY, provider TEXT NOT NULL, display_name TEXT NOT NULL,
  workspace_id TEXT, visible BOOLEAN NOT NULL DEFAULT true, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_vms.families (
  location_id TEXT NOT NULL REFERENCES p_vms.locations(id),
  family TEXT NOT NULL CHECK (family IN ('standard','memory','burstable','gpu')),
  arch TEXT NOT NULL CHECK (arch IN ('x86_64','aarch64')), sizes INT[] NOT NULL, mem_gib_per_vcpu INT NOT NULL,
  io JSONB NOT NULL, rate JSONB NOT NULL,                 -- billing `Rate` per vCPU-minute
  active_from TIMESTAMPTZ NOT NULL, set_by TEXT, PRIMARY KEY (location_id, family, arch, active_from));
CREATE TABLE p_vms.hosts (
  server_id TEXT PRIMARY KEY,                             -- p_compute.servers.id
  location_id TEXT NOT NULL, workspace_id TEXT,          -- NULL = platform host
  state TEXT NOT NULL CHECK (state IN ('onboarding','preparing','accepting','draining','maintenance',
    'unavailable','unreachable','retiring','retired')),
  health JSONB NOT NULL DEFAULT '{}', arch TEXT NOT NULL,
  total_cores INT NOT NULL, used_cores INT NOT NULL DEFAULT 0 CHECK (used_cores <= total_cores),
  total_hugepages INT NOT NULL, used_hugepages INT NOT NULL DEFAULT 0 CHECK (used_hugepages <= total_hugepages),
  pool_gib BIGINT NOT NULL, used_pool_gib BIGINT NOT NULL DEFAULT 0 CHECK (used_pool_gib <= pool_gib),
  burst_slice_cpus INT[], ipv6_prefix CIDR NOT NULL, ipv6_routed BOOLEAN NOT NULL,
  bundle_version TEXT, score_offset REAL NOT NULL DEFAULT 0, dedicated_workspace_id TEXT,
  monthly_price_minor BIGINT, currency TEXT, boot_id TEXT, facts JSONB NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_vms.host_cpus (server_id TEXT NOT NULL, cpu INT NOT NULL, core INT NOT NULL, socket INT NOT NULL,
  numa INT NOT NULL, sibling INT, reserved BOOLEAN NOT NULL, vm_id TEXT, PRIMARY KEY (server_id, cpu));
CREATE TABLE p_vms.host_bundles (version TEXT PRIMARY KEY, agent_version TEXT NOT NULL, vmm_version TEXT NOT NULL,
  vmm_sha256 TEXT NOT NULL, firmware JSONB NOT NULL, channel TEXT NOT NULL, signature TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_vms.vms (
  resource_id TEXT PRIMARY KEY,                           -- res_… (H01 envelope)
  workspace_id TEXT NOT NULL, location_id TEXT NOT NULL, name TEXT NOT NULL,
  family TEXT NOT NULL, vcpus INT NOT NULL, memory_gib INT NOT NULL, arch TEXT NOT NULL,
  state TEXT NOT NULL, state_reason TEXT, host_id TEXT, cpuset INT[], uid INT UNIQUE,
  placement_group_id TEXT, image JSONB NOT NULL, ipv6 CIDR, mac MACADDR NOT NULL,
  user_data_sealed TEXT, user_data_sha256 TEXT, ssh_key_ids TEXT[] NOT NULL DEFAULT '{}',
  maintenance JSONB,                                      -- H01 MaintenanceWindow; NULL = any time
  serves JSONB, bill_to TEXT NOT NULL DEFAULT 'workspace', pool_id TEXT,
  allocation_report JSONB, rebuild_count INT NOT NULL DEFAULT 0, vmm_version TEXT, booted_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at TIMESTAMPTZ, purge_after TIMESTAMPTZ);
CREATE TABLE p_vms.volumes (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('boot','data')),
  vm_id TEXT, host_id TEXT NOT NULL, size_gib INT NOT NULL, backend TEXT NOT NULL DEFAULT 'dm-crypt',
  dek_sealed TEXT NOT NULL, key_ref TEXT,               -- key_ref: H32/H34 KMS key + version when used
  state TEXT NOT NULL, io JSONB NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at TIMESTAMPTZ, shredded_at TIMESTAMPTZ);
CREATE TABLE p_vms.ssh_keys (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, account_id TEXT, name TEXT NOT NULL,
  public_key TEXT NOT NULL, fingerprint TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (workspace_id, fingerprint));
CREATE TABLE p_vms.custom_images (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL,
  version INT NOT NULL, arch TEXT NOT NULL, size_gib INT NOT NULL, store_key TEXT NOT NULL,
  identity_sealed TEXT NOT NULL, sha256 TEXT NOT NULL, source JSONB NOT NULL, state TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (workspace_id, name, version));
CREATE TABLE p_vms.host_images (server_id TEXT, digest TEXT, family TEXT, lv TEXT NOT NULL,
  last_used_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (server_id, digest));
CREATE TABLE p_vms.placement_groups (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, location_id TEXT NOT NULL,
  name TEXT NOT NULL, policy TEXT NOT NULL CHECK (policy IN ('spread','spread-soft')));
CREATE TABLE p_vms.pools (id TEXT PRIMARY KEY, location_id TEXT NOT NULL, family TEXT NOT NULL, vcpus INT NOT NULL,
  image JSONB NOT NULL, boot_gib INT NOT NULL, min INT NOT NULL, max INT NOT NULL, target INT NOT NULL,
  autoscale BOOLEAN NOT NULL DEFAULT false);
CREATE TABLE p_vms.billing_spans (id BIGSERIAL PRIMARY KEY, workspace_id TEXT NOT NULL, subject TEXT NOT NULL,
  meter TEXT NOT NULL, quantity INT NOT NULL, rate_key TEXT NOT NULL, span TSTZRANGE NOT NULL,
  EXCLUDE USING gist (subject WITH =, meter WITH =, span WITH &&));   -- needs btree_gist (contrib)
CREATE TABLE p_vms.usage_emitted (span_id BIGINT, hour TIMESTAMPTZ, PRIMARY KEY (span_id, hour));
```

`sealed_columns`: `vms.user_data_sealed`, `volumes.dek_sealed`, `custom_images.identity_sealed`. Backfill none.
`p_compute.servers.role` (`node` default, `vm-host`) is an expand migration in `compute` (H04 owns the table).
Ids: `vol_`, `sshk_`, `img_`, `pgrp_`, `vmp_` + ULID; VMs use their `res_` id.

## 2. Contracts

- `crates/contracts/vm`: `MachineSpec { family, vcpus, arch, image: ImageChoice, boot_gib, nics, ssh_key_ids,
  user_data: Option<SecretRef>, placement_group, maintenance, join_as_node }`; `Machines` slot (`create(spec,
  ServiceOwner { serves, bill_to })`, `take(pool, ServiceOwner)`, `destroy`, `status`, `wait_running(timeout)`,
  `serial_tail(bytes)`); `NicPlumbing` slot (`nic_config(vm, networks) -> Vec<NicConfig>`; `NicConfig { mac,
  addresses, routes, mtu, ruleset_ref }`); `VmState`.
- `crates/contracts/deploy::workload`: `machine: Option<MachineSpec>` (serde default, hashed; a workload with a machine
  has no processes — validator rule).
- `crates/contracts/node-proto` host-mode commands: `host.facts`, `host.health`, `host.prepare {step}`, `vm.apply
  {generation, vms[]}` (full desired state of the host, generation-guarded like H05 decision 7), `vm.observe`,
  `vm.serial.open|read`, `image.ensure {digest, url, size}`, `volume.create|grow|destroy`, `volume.send|recv {ticket}`,
  `task.status|clean {key}`. Secret fields (`open_key`, `user_data`, enrollment token) use the `Secret` newtype:
  never serialised into logs or `desired.json`, zeroized on drop.
- `crates/contracts/provisioner`: `ImageCatalogue` slot (`resolve(family, channel|version, arch, format)`,
  `record_acceptance(version, target, result)`).
- `crates/contracts/billing`: `Meter::{VmVcpuMinutes, VolumeGibHours}` (+ `as_str`, `ALL`), `GatedWork::VmCreate`.

## 3. Agent host mode (`crates/runner-agent`, static binary, root)

| Module | Does |
|---|---|
| `host` | facts (`/proc/cpuinfo`, `/sys/devices/system/cpu/*/topology`, NUMA, `lsblk -J`, PCI + IOMMU groups), preparation steps, health checks with the 5-reading debounce done in One |
| `task` | long operations as transient units `ever-task-<sha256(key)[..16]>` (`systemd-run --remain-after-exit`, stdin from a tmpfs file deleted at start): `status` → `not-started|running|succeeded|failed{exit, stderr_tail}`, `clean` → removes the unit; the same key always maps to the same unit (idempotent after agent crashes) |
| `vmm` | per-VM unit and argument file (`/var/lib/ever-one/vms/<id>/vm.args`), uid allocation from the One-assigned uid, hugetlbfs mount, slice (`AllowedCPUs`, `MemoryMax`, `io.max`), VMM API client (hyper over the unix socket) |
| `disk` | thin LVs, `cryptsetup luksFormat/open/close/erase` with keys on stdin, sparse image write, grow, `blkdiscard`, mapped-extent listing for moves |
| `vnet` | netns, veth, tap (rtnetlink, MIT), anti-spoofing and baseline nftables tables loaded atomically with `nft -f`, NDP proxy entries |
| `seed` | NoCloud `CIDATA` vfat image in tmpfs (`fatfs`, MIT) |
| `serial` | permanent socket attachment, 1 MiB rotating log, 64 KiB scrollback, boot-marker and panic-pattern detection; sessions through H18's console relay (the agent dials `/rt/console/{id}`; no `pty` frames on the link) |
| `move` | `volume.send/recv` over TLS with node certificates, port 7443/tcp open only between hosts of the same scope and location |

Per-VM files hold no secrets; the seed lives in `/run/ever-one/vms/<id>/`. On start the agent compares each VM's
running state with `desired.json` and reconciles (spec decision 34).

## 4. Programs (H02)

| Program | Steps |
|---|---|
| `vmhosts.prepare` | `validate` → `confirm` → `install_packages` → `install_bundle` → `kernel_params` → `storage_pool` → `network` → `reboot` → `wait_boot_id` → `verify` (smoke VM) → `accept`; each remote step is an agent task |
| `vmhosts.lifecycle` | reconciler per host; signals `drain`, `accept`, `reboot`, `patch`, `hardware_reset`, `retire`, `checkup`; `patch` = `drain` → child `vms.move` per VM (each waits for its window) → `reboot` → `verify` → `accept` |
| `vmhosts.rollout` | per bundle and location: `canary_install` → `canary_smoke` → `watch(30 min)` → `wave(10 %)` → `wave(rest)`; `halt` on a failed smoke VM or unhealthy wave |
| `vms.converge` | reconciler per VM (exclusivity `resource-lifecycle`): `gate` → `allocate` (retry in `waiting-for-capacity`) → `image` → `volume` → `seed` → `start` → `wait_marker` → `running`; stop/release/start/resize/rebuild/delete are label paths on the same program; `on_fail` frees an allocation it made |
| `vms.move` | `stop` → `allocate_target` → `ticket` (one-time transfer ticket, 1 h) → `send/recv` (tasks on both hosts) → `start_target` → `verify_marker` → `keep_source(24 h)` → `shred_source` |
| `vms.capture` | `stop?` → `archive` (agent task: open volume, tar → zstd → age to the image store with a presigned upload) → `verify` (`workspace-export` `verify`) → `register` |
| `vms.pool` | per pool: keep `ready = target`; `autoscale` recomputes `target` every 5 min from EWMA demand |

Schedules: `vms.billing.emit` (hourly), `vms.purge` (hourly: tombstones past grace → shred), `vms.images.gc` (daily:
host caches unused 30 days), `vms.capacity.check` (minute: capacity events).

## 5. The allocator

`alloc::candidates(tx, request)` is one SQL statement (hosts ⨝ free `host_cpus` counts per NUMA node ⨝ `host_images`
⨝ placement-group members ⨝ in-flight allocations) returning ≤ 50 rows; `alloc::score` is a pure function with
vector tests; `alloc::commit` locks `p_vms.hosts` row then the chosen `host_cpus` rows in CPU order (`FOR UPDATE SKIP
LOCKED`), re-checks, updates counters and the VM row in one transaction. Budget: p99 < 50 ms on a seeded corpus of
1,000 hosts and 20,000 VMs (constitution V).

## 6. Frontend (`packages/plugins/vms`)

Routes `/projects/:p/vms` (list, live on topic `vms`), create dialog with dependent options (location → family →
size → image → keys → network from H32 when present) and a price-per-hour line from the rate, VM detail (state,
addresses, metrics charts from H16, serial console tab, H02 program timeline, allocation explanation), workspace pages
`/settings/ssh-keys`, `/settings/vm-images`, `/settings/vm-hosts` (BYO), staff board `/admin/vm-hosts` (utilisation
heat map, health, bundle versions, capacity queue).

## 7. Tests

- **`vmhost-fake`** (in `crates/plugins/vms` test utils): an in-memory host answering every host-mode command with
  fault profiles (slow task, crash mid-task, link loss, reboot); drives unit and integration tests on real Postgres.
- **KVM tier** (`RUNNER_KVM`, like spec 020): `tools/vmhost-sandbox` (Ubuntu 24.04 with nested KVM and two virtual
  NVMe) runs onboarding, create, console, move, reboot and the conformance scenarios; skipped with a notice elsewhere.
- Secret proofs: planted DEK and user-data scanned on the sandbox disk and in logs/events (with controls).

## 8. Phases

1. Contracts, migrations, `vmhost-fake`, `vm-host` adapter skeleton in conformance (A-H31-15 partial).
2. Host mode: facts, validation, preparation, health, BYO/platform onboarding (A-H31-1, 14 partial).
3. VMs: VMM units, boot volumes, seed, network minimum, serial, create/stop/start/delete (A-H31-2, 3, 6, 10–12).
4. Allocator, placement groups, capacity waits (A-H31-4, 5).
5. Images: catalogue slot, host cache, custom images (A-H31-13).
6. Operations: resize, rebuild, moves, windows, host lifecycle, reboot recovery, bundle rollout (A-H31-7, 9, 14, 17).
7. Pools in the platform service workspace, `Machines` slot, billing spans, gate, quotas (A-H31-8, 16).
8. Surfaces, console, docs (`docs/platform/vms.md`, `docs/self-hosting/vm-hosts.md`) (A-H31-18).
