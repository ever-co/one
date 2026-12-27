# Spec H58: MicroVM machines — an image runs as its own small virtual machine that starts in well under a second, sleeps to a snapshot and wakes from it

**Parents:** [H03](../024-compute-targets/spec.md), [H04](../025-node-agent/spec.md), [H05](../026-node-runtime/spec.md),
[H30](../051-security-isolation/spec.md), [H31](../052-virtual-machines/spec.md) (phase 1),
[H13](../034-volumes-storage/spec.md), [H18](../039-terminal-files/spec.md), [H26](../047-node-pools/spec.md),
[H38](../059-autoscaling-scale-to-zero/spec.md) (decision 31); the H58 row of the [README](../hosting/README.md).

---

## 1. What this adds

Containers share the host kernel; H31's virtual machines take a minute and whole cores. A **machine** sits between
them: an OCI image booted as a micro virtual machine with its own kernel, created once, then started, stopped,
suspended and resumed in milliseconds. It carries sandboxes (H45), suspend and resume (H38) and level `vm` (H30).

| Piece | Where |
|---|---|
| **Plugin `machines`**: machines, versions, leases, intents, snapshots, templates, machine hosts, meters | new `crates/plugins/machines`, schema `p_machines` |
| **The contract**: `MachineConfig`, states, slot `MicroMachines`, trait `MachineEngine`, conformance kit | new `crates/contracts/microvm` (T1) |
| **Engines** in the agent: `firecracker`, `container` (the fallback), `fake` | agent module `microvm` |
| **The guest**: our kernel build, `ever-init` (PID 1), the guest API, the platform socket | `crates/ever-init`, `crates/contracts/guest-proto` (T1) |
| **Root device, snapshots, templates**, the chunked artefact store | agent `microvm::{rootfs,snap}`; `storage` contract |
| **Machines as a runtime of any resource**; `suspend` / `resume` for H38 | `target-node`, `node-proto` (additive) |
| **Routes for objects that are not resources**: `EdgeSources`, `Upstream::Machine` | `crates/contracts/edge` (additive) |

## 2. User scenarios

1. **A machine from an image (P1).** `ever-one machine create api --image …@sha256:… --memory 512` prepares the root
   device once (seconds); `start` boots in under 300 ms; `stop` and `start` repeat that with a fresh root disk.
2. **Suspend and resume (P1).** A machine with a counter in memory is suspended, uses no memory, and
   resumes in under 300 ms with the counter intact; after a host reboot the same call cold-boots it.
3. **Create by restore (P1).** A machine from template `py` serves in under 200 ms: it resumes the template's memory.
4. **Any resource as a machine (P1).** With `isolation_min: vm`, `web` rolls out with each replica in its own machine
   and no failed request; terminal and logs work as usual. *Test:* `compute-conformance`.
5. **No hardware virtualisation (P1).** The same create works with engine `container`; `suspend` answers `409
   unsupported`; `require.isolation: vm` is refused with the probe's reason.
6. **An outside deployer (P2)** leases three machines, cordons one, updates it, waits for `started`, uncordons; a
   second deployer gets `409 lease_held`.

## 3. Decisions

### 3.1 Ownership and the seam with H31

1. **A new plugin `machines`** (ids `mch_` machine, `mtp_` template,
   `msn_` snapshot, `mit_` intent) depends on no plugin: agents through H04's dispatcher slot, placement through
   `crates/scheduler` (H26), volumes through `VolumeTarget` (H13), sessions through H18, spans and quotas through H24.
2. **Three objects are called "machine"; they stay apart.** Spec 018's agent machines (`provisioner`) and H31's
   virtual machines (`crates/contracts/vm`: `Machines`, `workload::MachineSpec`, kind `vm`) are unchanged. H58's
   types live in `crates/contracts/microvm` (`microvm::MachineConfig`, slot `MicroMachines`); CLI noun `machine`.
3. **A machine is not an H01 resource** (no release, rollout or tombstone: machines are made by the thousand in under
   a second). It belongs to a workspace, project and environment and has an **owner**: `api`, `resource` (one
   replica, decision 47), `sandbox` (H45), `runner` (H33), `template` (a build). Only `api` machines accept
   mutations from this API; others answer `409 owned`.
4. **The seam with H31.**

   | H31 owns | H58 owns |
   |---|---|
   | bare-metal onboarding in host mode, kernel parameters, huge pages, the VM pool, core pinning, the allocator, kind `vm-host` | the machine object and lifecycle; machine hosts as a role of a node |
   | the VMM for full virtual machines: firmware, cloud images, cloud-init, serial console, dedicated cores | a second, lighter VMM path: direct kernel boot, no firmware, no cloud-init, shared cores |
   | VM images, boot volumes, the host bundle, VM meters | OCI image to root device, guest kernel and init, snapshots, templates, the machine bundle, machine meters |

   Machines run on **(a)** any node with the role `machines` whose probe passes (decision 37), needing nothing from
   H31, and **(b)** an H31 VM host, only inside a fixed **reserve** its preparation leaves outside huge pages and
   pinned cores (`machines_reserve { cores, memory_gib }`, default none). H58 never calls H31's allocator or VMM.
5. **What H58 needs from H31 phase 1, exactly:** the `Secret` newtype and host-mode command naming in `node-proto` and
   `p_compute.servers.role`. If H31 phase 1 is not built when H58 phase 1 starts, H58 phase 1 adds `Secret` with the
   same definition. The agent's network helpers (namespace, veth, tap, anti-spoofing: H31's `vnet`) are one module,
   created by whichever of H31 phase 3 and H58 phase 2 is built first. No other code is shared.

### 3.2 The machine object and its API

6. **The row:** `id`, workspace, project, environment, `name` (unique per environment), `owner`, `state`, `desired`,
   `version`, `config`, `image_digest`, `template_id`, `engine`, `isolation`, `host_id`, `address`, `cordoned`,
   `lease`, `standby_for[]`, `restart_count`, `last_exit`, `metadata`, `timings`. Instance id = `<id>:v<version>`.
7. **`MachineConfig`** (`machine.schema.json`; defaults stay out of the hash):

   | Field | Default | Meaning |
   |---|---|---|
   | `image` \| `template` \| `from` | — | a digest-pinned OCI reference, `mtp_…`, or a snapshot `msn_…` |
   | `guest { cpus, memory_mib, kernel }` | 1, 256, `default` | 1–16 shared vCPU; 128–32,768 MiB; a kernel of the bundle |
   | `rootfs { size_mib, persist }` | 8,192, `none` | writable layer; `none` = reset at every start, `always` = kept |
   | `init { entrypoint[], cmd[], user, workdir, tty, stop_signal, stop_timeout_s, on_restore[] }` | from the image; 5 s | `on_restore` runs after a restore or resume |
   | `env`, `secrets[]`, `files[]` | — | plain values; H09 references (delivered as H30 decision 17); H13 `File` mounts |
   | `mounts[] { volume \| snapshot, path, read_only }` | — | decision 41; a disk snapshot mounts read-only |
   | `network { attach, egress }`, `services[]`, `checks[]` | `environment`, `policy` | decisions 43–45; H05 decision 8's probes |
   | `restart { policy, max_retries }`, `auto_destroy` | `on-failure`, 10, false | `no`, `on-failure`, `always` |
   | `autostop { after_seconds, action }` | off | `stop` or `suspend` when idle (decision 18) |
   | `standby_for[]`, `metadata`, `identity { audiences[] }`, `require { isolation, features[] }` | — | decisions 17, 46, 50 |
8. **Verbs:** `create`, `get`, `list`, `update`, `start`, `stop`, `restart`, `signal`, `suspend`, `resume`,
   `destroy`, `wait`, `exec`, `cordon`, `uncordon`, `move`, `lease.acquire|refresh|release`, `metadata.set|delete`,
   `holds.create|release`, `versions`, `events`, `snapshots.*`, `templates.*`, `hosts.*`. A mutating verb answers at
   once with the machine in a transient state; `?wait=<state>&timeout=<s>` (≤ 60) blocks until that state.
9. **Create is idempotent by `Idempotency-Key`** (≤ 128 characters): a retry replays the stored answer for 24 hours.
   H36 makes this API-wide later; it is built here first.

### 3.3 Lifecycle

10. **States.** Persistent: `created`, `started`, `stopped`, `suspended`, `released`, `failed`, `destroyed`; transient:
    `creating`, `starting`, `stopping`, `suspending`, `resuming`, `updating`, `moving`, `destroying`.

    | Transition | Keeps | Cost |
    |---|---|---|
    | `create` → `created` | — | place, pull, prepare the root device: seconds; may fail with `Capacity` |
    | `start` from `created` or `stopped` | volumes; the writable layer only with `persist: always` | a boot or a restore within decision 23's budget |
    | `stop` | volumes; the prepared root device | stop signal, then kill after `stop_timeout_s` (≤ 300) |
    | `suspend` / `resume` | memory, CPU and device state, writable layer, volumes | decision 33; an invalid snapshot means a cold start |
    | `release` (decision 42) | config, volumes, a stored disk snapshot with `persist: always` | the next start places and prepares again |
11. **Create is separate from start.** `create` does everything slow and fallible once
    (placement, pull, flattening, the writable layer, volume checks); `start` boots or restores what is prepared and
    never pulls. `create { start: false }` stops at `created`; the default starts.
12. **Exit and restart** are applied by the agent on the host: back-off 1 s to 5 min, reset after 10 healthy minutes;
    `on-failure` retries a non-zero exit `max_retries` times, then `failed`; a clean exit leaves the machine
    `stopped` (a workload may stop itself and be woken by a request); `auto_destroy` destroys it at exit.
13. **Update and versions.** `update` takes a full config: stop, apply, start as version `n + 1` (fast when the image
    is unchanged). Metadata, cordon and leases make no version. Mounts of a `persist: always` machine cannot change
    (`409 mounts_immutable`). The last 20 versions are kept.
14. **Leases.** `lease.acquire { ttl_seconds ≤ 600, description }` returns a nonce (stored hashed); while it lives,
    a mutating call without `Ever-Machine-Lease: <nonce>` answers `409 lease_held` with the holder and expiry. Owners
    other than `api` hold a permanent system lease.
15. **Cordon.** A cordoned machine keeps running and leaves every upstream set; `create { cordoned: true }` starts it
    out of rotation.
16. **Wait.** `GET …/{id}/wait?state=&version=&timeout=` (≤ 60 s) answers at the state event, `408` otherwise; it
    reads the outbox stream and calls no host.
17. **Standby.** A `created` machine with `standby_for: [mch_…]` on another host is started when a primary is `failed`
    for a host reason or its host is `unreachable` for 90 s; the primary gets a queued `stop` (fencing). Machines
    with volumes cannot have standbys.
18. **Autostop, autostart, holds: decided per machine by its host, by events.** A machine is idle when it has no
    in-flight request or connection on a service (H38's activator counts), no running exec, no session output within
    `after_seconds`, and no hold; then `autostop` stops or suspends it. A **hold** (`holds.create { name, ttl_seconds
    ≤ 3,600 }`, also through the platform socket) keeps it awake and expires by itself. A service with `autostart`
    registers in the activator's table (H38 decision 21) as `machine:<id>:<port>`: a request starts or resumes the
    machine inside H38's hold. All of it works with the link down.
19. **How a transition runs.** An action validates, places (decision 38) and writes the row, an **intent** and the
    outbox event in one transaction; it calls no agent (H02 decision 10a). Program `machines.host` (one per host,
    woken by `NOTIFY`) sends pending intents; the agent journals each and runs every machine as a **persisted state
    machine on the host**, so a crash on either side resumes mid-operation and a re-sent intent is a no-op.
    Results return as `machine.event` frames. Intents of one machine run in order; an older generation
    is refused. With the link down the host keeps machines running and buffers events.

### 3.4 The VMM, the jail, the guest

20. **One VMM for microVMs: Firecracker (Apache-2.0)**, the released binary pinned by SHA-256, one process per
    machine, driven over its API socket; operated, never linked. It lacks device passthrough, shared directories and
    live migration, so H31 keeps Cloud Hypervisor (Apache-2.0 and BSD-3-Clause); column
    `engine` leaves room for it here later. We build no VMM. A Rust microVM library for personal computers
    (microsandbox on libkrun, both Apache-2.0) is **tried, not adopted**.
21. **The jail.** The VMM's own jailer starts each VMM in a private chroot (`/srv/ever-machines/<id>/`), under its own
    uid (2,100,000–2,899,999 per host, disjoint from H31's), its own mount, PID and network namespaces and a cgroup
    v2 slice (`cpu.max` = `cpus`, `memory.max` = guest memory + 64 MiB), with the VMM's seccomp filters, no
    capability and `no_new_privs`. Only the agent reaches the API socket.
22. **The machine bundle** = VMM + jailer + guest kernels + `ever-init`, pinned by SHA-256, signed as H30 decision 23
    says and verified before use; rolled out per pool in H04's waves behind a canary host that boots a smoke
    machine. Running machines keep their VMM until their next start; a suspended one cold-starts after a change.
23. **Devices and the start budget.** Read-only init and image devices, the writable layer, ≤ 8 volume or snapshot
    devices, one network interface, one host–guest socket device, entropy, a balloon for free-page reporting, a
    serial port into a 1 MiB ring. **Budget, p95 on the reference host** (8 cores, NVMe; the KVM CI tier), from
    "agent accepts the intent" to "main process started": cold boot ≤ 300 ms; restore from a template ≤ 200 ms at
    512 MiB; resume ≤ 300 ms at ≤ 2,048 MiB; create with a cached image ≤ 1 s. Every start event carries `timings
    { path: boot | restore | resume, queue_ms, prepare_ms, vmm_ms, init_ms, process_ms, ready_ms }`.
24. **The guest kernel is built by us** from an upstream long-term line the VMM supports (6.1 or newer), by spec
    020's pipeline, without modules or an initial RAM disk: paravirtual drivers, ext4, squashfs, overlayfs, cgroups
    v2, namespaces, seccomp, nftables, RNG reseeding on restore. Two per bundle (`default`, `previous`). GPL-2.0: an
    operated artefact published with its configuration and source reference. `kernel_args` come from an allow-list.
25. **`ever-init` is PID 1**, a static Rust binary on the init device: mount the pseudo file systems; read the **run
    configuration** from the host over the socket device (never the command line or a disk: it holds secrets); build
    the root (image below, writable layer above, overlayfs) and switch into it; mount volumes; set host name,
    addresses and resolver; write secrets to tmpfs; start the main command as the image's user; reap children;
    forward signals; report the exit code; then serve decisions 26 and 27.
26. **The guest API** (`guest-proto` v1; capabilities named in `hello`): `exec` (TTY or
    pipes; durable sessions with an 8 MiB output ring), `files` (list, stat, read, write, mkdir, rename, remove,
    watch; H18 decision 21's path rules), `forward`, `ports`, `stats`, `freeze` / `thaw`, `configure` (identity,
    addresses, environment, secrets, clock, entropy), `activity`, `shutdown`. The agent speaks the protocol of the
    last three bundles; a template with an older init is rebuilt.
27. **The in-guest platform socket** `/run/ever/machine.sock` (HTTP; no token: the machine boundary is the
    credential): `GET /v1/machine`, `GET /v1/identity/<audience>`, `POST /v1/holds`, `/v1/suspend`, `/v1/stop`, and
    paths owners register (`/v1/checkpoints`, `/v1/policy/network`: H45). **There is no link-local metadata
    address**: it is the classic target of request forgery, and H30 blocks that range.

### 3.5 Root device, snapshots, templates

28. **Image to root device** (at `create`, on the host): pull by digest with H11's credentials grant (`oci-client`,
    Apache-2.0; no container engine needed) → **flatten** the layers top-down (a path already seen or hidden by a
    whiteout is skipped) into one read-only squashfs file per image digest (`backhand`, MIT or Apache-2.0),
    verifying every layer digest. One file serves every machine of that digest on the host.
29. **The writable layer** is a sparse ext4 file per machine, cloned from a pre-formatted seed (a reflink where the
    pool supports it), mounted as the overlay's upper layer; `persist: none` replaces it at every start. Nothing of
    the host's file system is shared with a guest.
30. **Caches.** Image files, template artefacts and chunks are evicted least recently used above 80 % of the pool,
    never while referenced; placement prefers a host that holds them (`p_machines.host_cache`). A fresh host asks
    pool peers before the registry or the store (mesh port 7421, node certificates).
31. **One artefact format** for everything that leaves a host: a manifest plus 4 MiB chunks named by the SHA-256 of
    their content, zstd-compressed, zero chunks omitted, each sealed with ChaCha20-Poly1305 under a key derived from
    the workspace's artefact key and the chunk hash (so identical chunks of a workspace are stored once); the
    manifest is authenticated and the artefact key sealed by One's ring. The **machine store** is a `storage`
    contract location (`storage-fs`, `storage-s3`; an H34 bucket of the service workspace on Ever's cloud). A chunk
    that fails verification stops the restore (`artefact_corrupt`).
32. **Disk snapshots** (`msn_…`, kind `disk`): `freeze` (≤ 5 s) → a reflink (else sparse) copy of the writable layer →
    `thaw`; `local`, then `stored` once uploaded. `restore` replaces the layer and restarts: about one restart. A
    snapshot outlives its machine, seeds new ones (`from`) and mounts read-only in any machine of the workspace. Kept
    30 days after last use; `keep_last` 1–10 per machine.
33. **Memory snapshots: suspend and resume.** `suspend` pauses the vCPUs, writes CPU, device and memory state to the
    host's **suspend area** and ends the VMM; `resume` starts a VMM that maps the memory file, so pages load on first
    touch. **Limits:** memory ≤ `suspend_max_memory_mib` (2,048; a host setting up to 8,192); about 1 s per GiB.
    **Valid only for** the same machine version, host and host boot, a compatible bundle, and 7 days; otherwise the
    start is cold: **the cold path always remains**. **The suspend area is encrypted with a key held only in kernel
    memory for one host boot** (a snapshot holds the machine's secrets; H30 decision 17), so a reboot destroys every
    suspend snapshot. After a resume the agent calls `configure` (clock, entropy) and `on_restore` runs.
34. **Snapshot-restore is the default start path where a template exists.** A **template**
    (`mtp_…`) is an image booted once to its ready point and captured. A machine made from it gets a private clone of
    the layer and maps the template's memory file privately: clean pages are shared between clones and load lazily;
    pages the build saw touched are read ahead. `configure` then gives it its own identity, addresses, environment,
    secrets, clock and entropy. Start paths in order: `resume` → `restore` → `boot`. **A template holds no secret
    and no identity.**
35. **The template build service** (program `machines.template_build`): a build machine (owner `template`, no network
    by default, no secret) boots the image → runs `build.steps[]` → waits for `ready { port | exec | delay_ms }` →
    records touched pages → captures and uploads. One memory artefact per **CPU class** (architecture and vendor
    family), built on demand; a host without one cold-boots from the template's disk. A bundle change makes a
    template `stale`: it is rebuilt in the background. Cache key = image digest, steps, guest config, bundle, class.
36. **Fork.** A `full` snapshot (memory and disk of a running machine, within the suspend limit) starts up to 16
    copies per call, each `configure`d as a new machine, on any host of the same CPU class; a `disk` snapshot forks
    into machines that boot fresh.

### 3.6 Placement, density, movement

37. **Machine hosts.** A server qualifies when it has the role `machines` (H04 decision 18; default on for platform
    nodes and for BYO servers whose probe passes), runs the agent as the static binary (H04 decision 1; a
    containerised agent reports `agent_packaging` and the switch), and passes **`microvm.probe`**: `/dev/kvm` answers,
    second-level address translation, a supported host kernel, cgroups v2, `/dev/net/tun`, `cryptsetup`, ≥ 20 GiB in
    the machine pool, and a timed **smoke boot**. The result (engines, features, CPU class, a reason for every "no")
    is in `p_machines.hosts`, on the server page, and re-checked at each agent start and bundle change.
38. **The scheduler is H26's, not H31's.** Placement uses the pure library `crates/scheduler` (H26 decisions 5–8)
    over `p_machines.hosts`, **synchronously in the action's transaction**: filters host
    state, engine and features, CPU class, volume locality, capacity; scores bin-pack, +30 for a cached image or
    template, spread for standbys; the explanation is stored. No host → `503 capacity` with per-filter counts.
    H31's allocator (pinned whole cores) is not used. A replica of a resource is placed by H26.
39. **Density.** A host offers `machines_share_pct` of its allocatable CPU and memory to `api`, `sandbox` and
    `runner` machines (100 when `machines` is its only role, 50 beside `run`, H31's reserve on a VM host); H26 sees
    the rest. Memory is not overcommitted by default (`memory_overcommit_pct` 100; ≤ 300 on BYO); vCPUs 4:1. Stopped,
    suspended and created machines hold no memory, so a start passes an **admission check** on the host and, on
    refusal, One moves the machine and starts it elsewhere. Cap `max_machines` 1,000 per host (4,000 by setting).
40. **Memory reclaim is later.** v1 lets a guest return freed pages; live limit changes (`guest.max_memory_mib`,
    reserved) and active reclaim are a later phase.
41. **Volumes.** A machine mounts H13 volumes of its environment with driver `image` (the file, opened by the host
    when encrypted, becomes a block device); a `dir` volume is refused (`volume_driver_unsupported`). The machine is
    placed on the volume's node; one started machine per volume unless every mount is read-only.
42. **Move, release, drain.** `move` is cold: stop → place → prepare on the target (a `persist: always` layer travels
    as a disk snapshot; a volume by H13's `volumes.move` first) → start; id, name and internal name stay, the address
    changes, a suspend snapshot is lost. A machine `stopped` or `suspended` for 14 days is **released** from its
    host. Host states `ready`, `cordoned`, `draining`, `unreachable`; a drain ends only when **outstanding work**
    (creates, starts, uploads, moves in flight) is zero, and H26's node drain waits for it.

### 3.7 Networking and identity

43. **One namespace per machine, routed.** It holds the tap, a veth to the host, anti-spoofing and one `/32` from the
    node's slice of `machine_cidr` (default `10.224.0.0/12`, a /20 per node, announced through H26's mesh); gateway
    and resolver are a link-local address on the host. `attach: environment` puts the machine in the environment's
    nftables set: it reaches and is reached by exactly what a container of that environment is (H30 decision 7,
    H26 decision 26). `isolated` reaches only its egress path.
44. **Services through the edge.** For objects that are not resources the `edge` contract gains slot **`EdgeSources`**
    (a plugin contributes routes for objects it owns, merged in `edge::compile`) and **`Upstream::Machine { machine,
    port }`**. `services[] { port, protocol, expose, auth, concurrency, autostart }`: `expose` `none`, `internal`
    (`<machine>.<env>.internal`) or `public` (host `<name>-<port>-<env>-<project>.<nonprod zone>`, shortened as H06
    decision 12; `auth` = H06's route gate, default `platform`); `concurrency` is H38's.
45. **The egress hook.** `network.egress`: `policy` (the environment's H30 policy), `open`, `none`, or `proxy`. Under
    `proxy` the namespace has **no route to anything**: outbound TCP is redirected to the node-local egress proxy
    with its original destination, DNS goes to the proxy's resolver, the rest is dropped. H58 builds the namespace
    side and tells the proxy `address → machine, policy`; the proxy and its policies are H45's.
46. **Identity.** `identity.audiences[]` yields H30 decision 18a's tokens with `sub = machine:<id>` (a replica keeps
    `resource:<id>`), refreshed by the agent and served only through the platform socket. Identity, addresses, host
    name, MAC address, entropy and clock are set after every boot, restore and fork: no two machines share any.

### 3.8 Machines as a target capability, and where they cannot run

47. **A machine engine beside the container engines (H05).** `apply.processes[].engine: container | microvm`
    (default `container`) is set by `target-node` when the resource's effective isolation (H30 decision 4) is `vm`
    or `Process.runtime.class` (`auto` default, `container`, `machine`; additive to H05 decision 11a) asks for it.
    Each replica is then a machine with owner `resource`, created and destroyed **by the agent** from desired state
    like a container, and mirrored into `p_machines.machines`. H05 holds unchanged: probes, restart policies, limits,
    logs, rolling rollouts, secrets, image volumes, exec and files (H18's commands map to the guest API), metrics.
    Refused with H05's `Policy` error: `resources.gpu` (H46), bind mounts, `dir` volumes. Allowed here and nowhere
    else on shared capacity: nested containers, `ptrace`, raw sockets, FUSE (H30 decision 5).
48. **Capability keys** (additive to H03 decision 7a): `machines`, `machine_engines[]`, `machine_features[]`
    (`memory_snapshot`, `disk_snapshot`, `template_restore`, `block_volumes`, `nested_containers`). With the
    `firecracker` engine a target's `isolation_levels[]` includes `vm`: satisfied per replica, on shared capacity.
49. **Suspend and resume for H38.** The `microvm` engine implements H05's optional `suspend(instance)` and
    `resume(instance)` (H38 decision 31); `target-node` reports `suspend_resume`. With `idle.action: suspend` the
    agent's `sleeper` suspends a replica and the activator resumes it inside the hold, under decision 33's rules.
50. **Without hardware virtualisation: the same API with engine `container`** (most rented virtual servers, personal
    computers whose hypervisor is taken): one container under H30's `sandboxed` runtime (`hardened` or `trusted`
    only on BYO targets that offer no more), with `ever-init` as first process, so guest API, socket and autostop
    behave the same.

    | | `firecracker` | `container` |
    |---|---|---|
    | isolation reported | `vm` | `sandboxed` / `hardened` / `trusted` |
    | lifecycle, versions, leases, cordon, wait, exec, files, services, egress hook, identity, disk snapshots | yes | yes |
    | suspend, resume, `full` snapshots, template memory | yes | no: `409 unsupported: memory_snapshot`; templates cold-start |
    | own kernel, nested containers | yes | no |
    | `dir` volumes | no | yes |

    A required level or feature the host lacks refuses the create (`422 isolation_unavailable`, with the probe's
    reason). `kubernetes` targets report `machines: false`; H45 maps sandboxes to pods itself.

### 3.9 Meters, quotas, events

51. **Meters (to H24), by time.** On Ever-managed capacity an `api`, `sandbox` or `runner` machine opens a span of
    **`MachineVcpuSeconds`** (billed vCPU = `max(cpus, ceil(memory_mib / 2048))`; at cost, H24 decision 9's method)
    while `started`; seconds are summed per subject and hour, not rounded to minutes. `suspended` machines,
    persisted layers, snapshots and templates bill **storage only** (`SnapshotGibHours`); `created`, `released` and
    reset-on-start `stopped` machines bill nothing; a replica stays on `WorkloadMinutes`; BYO adds nothing.
52. **Quotas** (Hobby / Pro / Enterprise): `machines.count` 10 / 500 / 5,000; `machines.started_vcpus` 8 / 256 /
    2,048; `machines.snapshot_gib` 20 / 500 / 5,000; `machines.templates` 5 / 100 / 1,000;
    `machines.creates_per_minute` 30 / 600 / 3,000. A spend-cap pause refuses create and API start; it never stops a
    machine, and autostart of an existing one is allowed (H38 decision 36).
53. **Events and series.** Topic `machines:<workspace>` (`id, name, state, version, host_id, owner_kind, path, at`);
    H17 events `machine.failed`, `machine.start_slow`, `machine_host.unavailable|available`,
    `machine.template_stale`; H16 series `machine_start_ms{path,q}`, `machines{state}`, `machine_host_share_used`.

### 3.10 Surfaces (constitution IX)

54. **Actions** `machines.*` = decision 8's verbs. **REST** `/v1/machines[/{id}[/<verb>]]`,
    `/v1/machines/snapshots|templates|hosts|usage`. **CLI** `ever-one machine create|list|show|update|start|stop|
    restart|suspend|resume|destroy|wait|exec|shell|cordon|lease|snapshot|restore|move`, `ever-one machine
    templates|hosts …`. **MCP** tools (`destructiveHint` on `destroy`, `restore`, `stop`). **Permissions:**
    `machines:read`, `machines:write`, `machines:exec`, `machines:manage` (templates, hosts, others' leases).
55. **Console** (`packages/plugins/machines`): a Machines page per environment (state, isolation, host, image,
    version, last start path and time), a machine page (timeline, config and versions, Terminal through H18, metrics,
    snapshots, leases), Templates, a **Machines tab on the server page** (probe result with every reason, share,
    cache), the staff hosts board; resource pages show "runs as machines" per process.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/machines` | T4 | new: `p_machines`, actions, programs, placement, intents, event sink, templates, quotas, spans, HTTP surface, topic |
| `crates/contracts/microvm`, `crates/contracts/guest-proto` | T1 | new: config, states, `MicroMachines`, `MachineEngine`, `EngineCaps`, conformance; guest API v1 |
| `crates/ever-init` | — | new static binary (musl): PID 1, guest API, platform socket |
| `crates/contracts/node-proto` | T1 | `microvm.probe`, `machine.intents`, `machine.observe`, `machine.bundle`, frame `machine.event`, `apply.processes[].engine`, `hello` capability `microvm`; `Secret` if H31 phase 1 has not added it |
| `crates/runner-agent` | T2 | module `microvm`: `engine_firecracker`, `engine_container`, `engine_fake`, `jail`, `rootfs`, `snap`, `net`, `guest`, `journal`, `idle` |
| `crates/contracts/edge`, `edge-caddy`, `edge-fake` | T1 / T4 | `EdgeSources`, `Upstream::Machine` |
| `crates/contracts/deploy`, `crates/contracts/billing` | T1 | decision 48's keys, `Process.runtime.class`; `Meter::MachineVcpuSeconds` |
| `crates/plugins/target-node`, `compute` | T4 | engine per process; `suspend_resume`; role `machines`; `machine_cidr` slices; `machine.event` to the sink |
| `crates/server`; `packages/plugins/machines` | T5 / — | CLI `ever-one machine …`, `ever-one loadtest machines`; decision 55's pages |
| `tools/machine-kernel`, `tools/machine-sandbox` | — | kernel build recipe; a KVM-tier host image for CI |

## 5. Surfaces

See decisions 54 and 55. Lists are keyset-paginated and filter by state, owner kind, host, template and metadata.

## 6. Acceptance criteria

- **A-H58-1** Additive: earlier workload hashes are unchanged; an agent without `microvm` in `hello` gets no machine
  command; with the plugin off, boot is green and no route exists.
- **A-H58-2** `machine-conformance` passes on `fake`, `container` and (KVM tier) `firecracker`, gated by `EngineCaps`:
  create without start, start, stop with root reset (control: `persist: always`), exec, files, update, restart, destroy.
- **A-H58-3** Decision 23's budgets hold over 200 runs each; start events carry `timings`; a 20 % regression fails nightly.
- **A-H58-4** A crash of the agent at every journal step and of the worker at every program step completes each
  intent exactly once; a re-sent intent changes nothing; an older generation is refused.
- **A-H58-5** Link down for 10 minutes: machines run, a crashed one restarts, autostop and autostart work, buffered
  events arrive once.
- **A-H58-6** No nonce → `409 lease_held`; expiry frees; owned machines → `409 owned`; cordon removes a running
  machine from upstreams within 2 s (control: uncordon).
- **A-H58-7** `wait` answers within 100 ms of the event, `408` at the timeout; no action route calls an agent fake;
  an `Idempotency-Key` retry creates one machine.
- **A-H58-8** Each VMM has its own uid, namespaces and slice and sees only its files; H30's isolation probes fail from
  inside a guest and find the opening in a mis-jailed control.
- **A-H58-9** Resume keeps memory under budget; the start is cold after a new version, a host reboot, a bundle
  change, 7 days, a move or a corrupted file; above the limit → `409`; a secret planted in guest memory is not found
  in clear on the host's disks.
- **A-H58-10** A disk snapshot of a running machine takes under 2 s on a reflink pool; restore returns deleted files
  after one restart; a stored snapshot restores on another host and mounts read-only in a second machine.
- **A-H58-11** 100 creates from a template meet the restore budget, each with its own id, address, host name, entropy
  and clock; a build with a secret is refused and the memory artefact holds none; a stale template cold-boots.
- **A-H58-12** Identical chunks are stored once per workspace; a flipped byte fails the restore (`artefact_corrupt`);
  nothing in the store is readable in clear.
- **A-H58-13** 200 concurrent creates never exceed a host's share and each has an explanation; a full fleet answers
  `503 capacity`; a start refused for memory is moved and started elsewhere; drain ends only at zero outstanding work.
- **A-H58-14** A `persist: always` machine keeps its files across a move; a released machine holds no slot and starts.
- **A-H58-15** A machine reaches and is reached only by its environment; a spoofed source is dropped (control); under
  `egress: proxy` a direct connection fails and reaches the proxy fake with its original destination; a public
  service answers on its host with its `auth`.
- **A-H58-16** `compute-conformance` passes on `target-node` with engine `microvm`, including H38's S5; a rollout of
  machine replicas under load loses no request; a GPU request is refused by name.
- **A-H58-17** Without `/dev/kvm`, decision 50's table holds row by row.
- **A-H58-18** An identity token comes only through the socket and is absent from files and templates; no link-local
  metadata address answers.
- **A-H58-19** A span exists exactly while a machine is started; a suspended one accrues storage only; ten 30-second
  runs in an hour bill 300 vCPU-seconds; replicas emit no machine usage.
- **A-H58-20** `ever-one loadtest machines`: 500 machines of 256 MiB on a 64 GiB host start at 20 per second and all
  answer; agent commands stay under 200 ms p99; destroy leaves no tap, namespace, uid, cgroup or file.
- **A-H58-21** A bundle with a bad signature or digest is refused; a failing canary smoke boot halts the rollout.
- **A-H58-22** Every action answers on REST, CLI and MCP; topics carry only allow-listed fields.

## 8. Not in this spec

Full virtual machines (H31); the sandbox product, warm pools, the egress proxy (H45); the autoscaling policy and the
activator (H38); volumes (H13); isolation rules (H30); pools and mesh (H26); CI runners (H33); accelerators (H46);
prices (H24); machines on Kubernetes targets; live migration; Windows or macOS guests.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H58-1 | VMMs for microVMs | Firecracker only; a `cloud-hypervisor` engine fits the same contract (memory hot-plug, shared directories). |
| Q-H58-2 | A machine as a resource kind | It is none: a light object with an owner; resources run *as* machines (decision 47). |
| Q-H58-3 | Scheduler | H26's library, called synchronously; never H31's allocator. |
| Q-H58-4 | Overcommit on Ever-managed hosts | Memory none, vCPU 4:1; stopped and suspended machines hold no memory and pass an admission check. |
| Q-H58-5 | Suspend limit | 2,048 MiB (H38's figure); a host setting may raise it to 8,192. |
| Q-H58-6 | Suspend snapshots off the host (resume elsewhere, upload only changed pages) | Not in v1: a snapshot stays on its host. |
| Q-H58-7 | A block device served from object storage, so a host loss loses nothing | Not in v1. The recovery point of a persisted layer is its last stored disk snapshot; the format is ready for it. |
| Q-H58-8 | Memory restore by file mapping, or page faults served from the store | File mapping of an artefact fetched at create. |
| Q-H58-9 | Distributing a GPL-2.0 guest kernel | A separate signed artefact from unmodified upstream sources, with configuration and source reference; never linked. |
| Q-H58-10 | The agent's packaging on machine hosts | A binary; a containerised agent reports the reason and the switch. |
| Q-H58-11 | Network range; release of idle machines | `10.224.0.0/12`, a /20 per node, configurable, IPv4 only in v1; released after 14 days. |
| Q-H58-12 | The library VMM on personal computers; a metadata address for old tools | Neither is built: no code path for the VMM, no metadata address. |

## 10. Constitution check

I (one plugin; an engine contract with two real providers and a fake) ✓ · II (linked crates MIT or Apache-2.0; the
VMM, the GPL-2.0 guest kernel and `cryptsetup` are operated, never linked) ✓ · III (no secret on a disk in clear;
time-only meters; plain-file exports) ✓ · IV (outbox; exec on the console channel) ✓ · V (A-H58-3, 20) ✓ · VI ✓ · VII
✓ · VIII (optional; works with `storage-fs`) ✓ · IX (decision 54) ✓ · XII ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

**H03:** keys `machines`, `machine_engines[]`, `machine_features[]`. **H04:** role `machines`; §4's `node-proto`
additions; the bundle as a signed helper download. **H05:** engine `microvm`; `apply.processes[].engine`;
`Process.runtime.class`; `exec.open` and `files.*` reach the guest API; runtime `suspend` / `resume`. **H06:**
`EdgeSources`, `Upstream::Machine`, the host shape of machine services. **H13:** `VolumeTarget::attach_block` for
`image` volumes. **H18:** session kind `machine`. **H24:** meter `MachineVcpuSeconds` with second-granular roll-up;
`SnapshotGibHours` covers machine snapshots, templates and persisted layers; decision 52's quotas. **H26:**
`machine_cidr` slices in `mesh.apply`; allocatable excludes `machines_share_pct`; drain waits for machine outstanding
work. **H30:** level `vm` is also satisfied per replica by the `firecracker` engine on shared capacity; boundary
**B21** guest ↔ VMM ↔ host. **H31:** preparation takes `machines_reserve { cores, memory_gib }`; such a host may carry
role `machines`. **H38:** activator keys `machine:<id>:<port>`; `suspend_resume` from `target-node`. **H16, H17,
H25:** decision 53's series and events; state chips `suspended`, `released`.
