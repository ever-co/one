# Plan H58: microVM machines

Spec: [spec.md](spec.md). Needs H03, H04, H05, H30 phase 1; H31 phase 1 for VM hosts; H26 phase 1 for pools; H38 for
autostart.

## 1. Data model (`p_machines`, migrations owned by the `machines` plugin)

```sql
CREATE TABLE p_machines.machines (                       -- mch_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  name TEXT NOT NULL, owner_kind TEXT NOT NULL CHECK (owner_kind IN ('api','resource','sandbox','runner','template')),
  owner_ref TEXT, state TEXT NOT NULL, state_reason TEXT,
  desired TEXT NOT NULL CHECK (desired IN ('started','stopped','suspended','destroyed')),
  version INT NOT NULL DEFAULT 1, generation BIGINT NOT NULL DEFAULT 0, config JSONB NOT NULL, config_hash TEXT NOT NULL,
  image_digest TEXT, template_id TEXT, engine TEXT NOT NULL, isolation TEXT NOT NULL, host_id TEXT, address INET,
  cordoned BOOLEAN NOT NULL DEFAULT false, lease_hash TEXT, lease_holder TEXT, lease_expires_at TIMESTAMPTZ,
  standby_for TEXT[] NOT NULL DEFAULT '{}', restart_count INT NOT NULL DEFAULT 0, last_exit JSONB, checks JSONB,
  metadata JSONB NOT NULL DEFAULT '{}', timings JSONB, snapshot_valid BOOLEAN NOT NULL DEFAULT false,
  placement JSONB,                                        -- the scheduler's explanation
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), started_at TIMESTAMPTZ,
  state_changed_at TIMESTAMPTZ NOT NULL DEFAULT now(), destroyed_at TIMESTAMPTZ);
CREATE UNIQUE INDEX machines_name ON p_machines.machines (environment_id, name) WHERE destroyed_at IS NULL;
CREATE INDEX machines_host ON p_machines.machines (host_id, state);      -- plus (workspace_id, state), GIN (metadata)
CREATE TABLE p_machines.versions (machine_id TEXT, version INT, config JSONB NOT NULL, config_hash TEXT NOT NULL,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (machine_id, version));   -- last 20 kept
CREATE TABLE p_machines.intents (                        -- mit_…; pruned 7 days after done
  id TEXT PRIMARY KEY, machine_id TEXT NOT NULL, host_id TEXT NOT NULL, generation BIGINT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('create','start','stop','restart','signal','suspend','resume','update','cordon',
    'snapshot','restore','destroy','prepare_template')), payload JSONB NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','sent','done','failed')), error JSONB,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), sent_at TIMESTAMPTZ, done_at TIMESTAMPTZ);
CREATE INDEX intents_pending ON p_machines.intents (host_id, id) WHERE state IN ('pending','sent');
CREATE TABLE p_machines.hosts (
  server_id TEXT PRIMARY KEY, workspace_id TEXT, pool_id TEXT, state TEXT NOT NULL DEFAULT 'ready'
    CHECK (state IN ('ready','cordoned','draining','unreachable')), engines TEXT[] NOT NULL, features TEXT[] NOT NULL,
  cpu_class TEXT, arch TEXT NOT NULL, probe JSONB NOT NULL, smoke_boot_ms INT, bundle_version TEXT, cidr CIDR,
  share_pct INT NOT NULL DEFAULT 100, cpu_overcommit_pct INT NOT NULL DEFAULT 400, memory_overcommit_pct INT NOT NULL DEFAULT 100,
  suspend_max_memory_mib INT NOT NULL DEFAULT 2048, max_machines INT NOT NULL DEFAULT 1000,
  total_cpu_m INT NOT NULL, total_memory_mib INT NOT NULL, used_cpu_m INT NOT NULL DEFAULT 0,
  used_memory_mib INT NOT NULL DEFAULT 0, machines INT NOT NULL DEFAULT 0, outstanding INT NOT NULL DEFAULT 0,
  CHECK (used_memory_mib <= total_memory_mib * share_pct / 100 * memory_overcommit_pct / 100),
  CHECK (machines <= max_machines), updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_machines.host_cache (server_id TEXT, kind TEXT, key TEXT, bytes BIGINT, last_used_at TIMESTAMPTZ,
  PRIMARY KEY (server_id, kind, key));                    -- kind: image | template | snapshot
CREATE TABLE p_machines.bundles (version TEXT PRIMARY KEY, channel TEXT NOT NULL, vmm JSONB NOT NULL, jailer JSONB NOT NULL,
  kernels JSONB NOT NULL, init JSONB NOT NULL, snapshot_format TEXT NOT NULL, guest_proto INT NOT NULL,
  signature TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_machines.snapshots (                      -- msn_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, machine_id TEXT, name TEXT, kind TEXT NOT NULL CHECK (kind IN ('disk','full')),
  state TEXT NOT NULL CHECK (state IN ('creating','local','stored','failed','deleted')), host_id TEXT, manifest_key TEXT,
  key_sealed TEXT, bytes BIGINT, cpu_class TEXT, bundle_version TEXT, source_version INT, expires_at TIMESTAMPTZ,
  last_used_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_machines.templates (                      -- mtp_…
  id TEXT PRIMARY KEY, workspace_id TEXT, name TEXT NOT NULL, spec JSONB NOT NULL, build_key TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('building','ready','stale','failed','deleted')), image_digest TEXT NOT NULL,
  disk_manifest TEXT, key_sealed TEXT, bytes BIGINT, bundle_version TEXT, error JSONB,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (workspace_id, name));   -- NULL workspace = system
CREATE TABLE p_machines.template_memory (template_id TEXT, cpu_class TEXT, manifest_key TEXT NOT NULL, prefetch_key TEXT, bytes BIGINT, state TEXT NOT NULL, PRIMARY KEY (template_id, cpu_class));
CREATE TABLE p_machines.holds (machine_id TEXT, name TEXT, expires_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (machine_id, name));
CREATE TABLE p_machines.idempotency (workspace_id TEXT, key TEXT, request_hash TEXT NOT NULL, response JSONB, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (workspace_id, key));   -- kept 24 h
CREATE TABLE p_machines.events (id BIGSERIAL PRIMARY KEY, machine_id TEXT NOT NULL, version INT, kind TEXT NOT NULL, detail JSONB, at TIMESTAMPTZ NOT NULL DEFAULT now());   -- kept 30 days
```

`sealed_columns`: `snapshots.key_sealed`, `templates.key_sealed`, `artefact_keys.key_sealed` (`p_machines.artefact_keys
(workspace_id PK, key_sealed)`). Ids are registered in `ObjectResolvers`. Host counters change only inside placement
and event-sink transactions; a daily reconcile recomputes them.

## 2. Contracts

- **`microvm`** (T1): `MachineConfig` (spec decision 7; serde, `deny_unknown_fields`, defaults skipped), `MachineState`,
  `MachineView`, `StartTimings`, `EngineCaps { isolation, memory_snapshot, disk_snapshot, template_restore,
  block_volumes, dir_volumes, nested_containers, own_kernel, suspend_max_memory_mib }`. **Slot `MicroMachines`**
  (struct with `install(provider)`, the `Releases` pattern; filled by `machines`): `create(&mut PgConnection,
  CreateMachine { owner, config, placement, cordoned, start, idempotency_key }) -> MachineView`, `intent(&mut
  PgConnection, id, Verb) -> MachineView` (`Start|Stop|Suspend|Resume|Destroy|Update(config)|Snapshot(kind)|
  Restore(msn)`), `get`, `list(owner)`, `wait(id, state, timeout)`, `open_stream(id, GuestStream::{Exec, Files,
  Watch, Forward}) -> Rendezvous` (H18's type), `hold(id, name, ttl)`, `ensure_template(spec) -> TemplateId`,
  `caps(target) -> Vec<EngineCaps>`. An empty slot answers `Unavailable`.
- **`MachineEngine`** (agent side, in the same crate): `caps()`, `prepare(spec) -> Prepared`, `boot(prepared, run)`,
  `restore(prepared, memory, run)`, `stop(id, signal, timeout)`, `kill(id)`, `suspend(id) -> SnapshotRef`,
  `resume(id, SnapshotRef)`, `snapshot_disk(id) -> LocalSnapshot`, `snapshot_full(id)`, `destroy(id)`, `observe() ->
  Vec<Observed>`, `guest(id) -> GuestChannel`. `conformance::run(factory)` holds scenarios M1–M14 (§7).
- **`guest-proto`** (T1): `Hello { version, capabilities[] }`, `RunConfig { hostname, addresses, routes, resolver,
  env, secrets: Vec<(String, Secret)>, files, mounts, user, workdir, argv, tty, limits, stop_signal }`, `Configure`
  (the same minus mounts, plus `clock`, `entropy`, `identity`), frames for `exec`, `files`, `forward`, `stats`,
  `freeze`, `thaw`, `activity`, `shutdown`, events `port`, `exit`, `session_output`. Length-prefixed, ≤ 1 MiB, bounded.
- **`node-proto`** (advertised as `microvm`): `microvm.probe`, `machine.bundle { version, urls, digests, signature }`
  (an H04 task), `machine.intents { items[] } → { accepted[], refused[] }`, `machine.observe → { hash, machines[] }`,
  frame `machine.event { machine, version, generation, kind, state, timings?, exit?, error? }`,
  `apply.processes[].engine`; `exec.open` and `files.*` accept target `machine:<id>`. **H13**: `attach_block`.
- **`edge`**: `EdgeSources` over `EdgeSource { routes(target) -> (Vec<HttpRoute>, Vec<L4Route>) }`, `Upstream::Machine
  { machine, port }`. **`deploy`**: capability keys, `Process.runtime.class`. **`billing`**: `Meter::MachineVcpuSeconds`.
- **Fakes:** `engine_fake` (scripted boot times, exits and faults: slow prepare, crash mid-intent, corrupt snapshot,
  refused admission); `machine-host-fake` answers every machine command over a fake link; `guest-fake` in process.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `machines.host` | reconcile per machine host; group `machine-host`, `Queue`; semaphores `checkup`, `drain`, `cancel` | `dispatch` (≤ 256 pending intents → `machine.intents`; mark `sent`) → `observe` (every 5 min: hash; orphans reported, missing machines → `failed {host_lost}`) → `wait` |
| event sink (slot provider behind `compute`'s link) | — | `machine.event` → row state, version, timings, `p_machines.events`, intent `done|failed`, host counters, spans open/close, outbox; resource-owned machines are upserted here |
| `machines.template_build` | program per template build | `gate` (quota, no secret in the spec) → `place` (a host of the wanted CPU class) → `build` (intent `prepare_template`: boot, steps, ready, trace, freeze, snapshot) → `upload` → `register` → `ready`; `on_fail` destroys the build machine |
| `machines.move` | program per machine | `stop` → `snapshot?` (`persist: always`) → `volume_move?` (H13 child) → `place` → `create` on target → `start` (if desired) → `destroy_source` |
| `machines.drain` | child of `machines.host` on `drain` | cordon → per machine by owner policy (`api`: move; `resource`: H26 reschedules; `sandbox`: its owner decides through `MicroMachines` events) → wait `outstanding = 0` → `drained` |
| `machines.standby` | durable consumer of `machine.failed` and host state | start the standby; queue the primary's `stop` |
| `machines.bundle_rollout` | program per bundle and pool | `canary` → `smoke` → `watch(30 min)` → `wave(10 %)` → `wave(rest)`; `halt` on a failed smoke boot |
| schedules | — | `machines.release` hourly (stopped or suspended for 14 days), `machines.snapshots_expire` hourly, `machines.cache_gc` daily, `machines.usage_roll` hourly, `machines.holds_expire` each minute, `machines.prune` daily |

Placement (`place.rs`): a `scheduler::Snapshot` from `p_machines.hosts` (the best five by score locked `FOR UPDATE
SKIP LOCKED`), `scheduler::schedule` with spec decision 38's filters and scores, counters and explanation written in
the caller's transaction. p99 < 20 ms on 1,000 hosts.

## 4. The agent (`crates/runner-agent::microvm`)

- **Paths:** pool `<data root>/machines/` (`images/<digest>.sqfs`, `templates/<id>/{disk.ext4,mem.<class>,vmstate}`,
  `m/<id>/{rw.ext4,journal,console.log}`, `chunks/`); jails under `/srv/ever-machines/<id>/`; the suspend area is a
  sparse file on the pool on a loop device, opened by `cryptsetup` (plain mode, 64 random bytes on stdin) and
  formatted at the first agent start after each host boot.
- **`jail`:** allocate uid and address → network namespace, veth, tap (`rtnetlink`, MIT) → the namespace's nftables
  table (anti-spoofing; egress mode) with `nft -f` → device files into the chroot → jailer → wait for the API socket.
- **`engine_firecracker`:** API client over the Unix socket (`hyper`): machine configuration, boot source (kernel,
  arguments `console=ttyS0 root=/dev/vda ro init=/ever-init quiet`), drives, network interface, socket device,
  balloon with free-page reporting, entropy; start, pause, snapshot create, snapshot load from a memory file.
- **`engine_container`:** one container through the node's engine provider (H05) with runtime `runsc` when present,
  `ever-init` bind-mounted read-only as the entrypoint, the guest socket as a Unix socket on tmpfs, the writable
  layer as an ext4 image mounted at the engine's upper directory when `persist: always`, else the engine's own layer.
- **`rootfs`:** registry client (`oci-client`), layer reader (`tar`, `flate2`, `zstd`), top-down merge with a seen-path
  set and whiteout handling, squashfs writer (`backhand`), `image.json`; per-size pre-formatted ext4 seeds made once
  with `mkfs.ext4` (a distribution program); clone by `FICLONE`, else a sparse copy.
- **`snap`:** `freeze` → clone → `thaw`; chunker (4 MiB, SHA-256, zstd, ChaCha20-Poly1305 with HKDF-derived keys),
  uploader with presigned URLs from One, verifying downloader, peer fetch on mesh port 7421 (mTLS, node certificates).
- **`journal`:** one append-only file per machine (`intent accepted → step … → done`), replayed at agent start; every
  step checks what exists before acting. **`idle`:** activity bits from `guest` (`execs`, `sessions`), the activator
  (`inflight`) and holds; one timer armed when all are zero, cancelled when any rises; at expiry `stop` or `suspend`.
- **`guest`:** the connection to `ever-init` (the VMM's socket device; a Unix socket for containers), the `RunConfig`
  hand-off, stream bridging to H18's relay and to `files.*`. **Host reboot:** the agent rebuilds namespaces and starts
  machines whose desired state is `started` and whose policy is not `no`, leasing secrets first.
- **The guest:** `tools/machine-kernel/config-<arch>` with a check that fails the build on any module or missing
  option; the init device is a 4 MiB squashfs (`ever-init`, a CA bundle); `configure.clock` steps the guest clock.

## 5. Frontend (`packages/plugins/machines`)

Routes `/projects/:p/environments/:e/machines` (list, live on the topic), machine detail (timeline, config and version
diff, Terminal through `@ever-one/console`, H16 charts, snapshots, lease banner), `/settings/machine-templates`, a
`serverTabs` entry "Machines", staff board `/admin/machine-hosts`; `StatusChip` states `suspended`, `released`.

## 6. Tests

- **Unit:** config validation and hash vectors; the state machine (every transition table row, `proptest` over intent
  sequences); placement filters and scores against vectors; the chunker (round trip, zero chunks, tamper); the
  layer merge against 30 fixture images compared with a reference unpack; lease and idempotency rules.
- **Integration (real Postgres;** `machine-host-fake`, `engine_fake`, `edge-fake`, `storage-fs`): spec scenarios;
  crash injection at every step of every program and every journal step (`ProgramHarness`); 200 concurrent creates;
  quotas; spans.
- **Conformance:** `machine-conformance` M1 create without start, M2 start and stop with root reset, M3 exec and
  files, M4 update, M5 suspend, resume, cold fallback, M6 disk snapshot, M7 template restore, M8 lease, M9 cordon, M10
  egress hook, M11 restart and exit, M12 destroy leaves nothing, M13 identity and socket, M14 volume — on `fake`,
  `container` (`node-sandbox`), `firecracker` (`tools/machine-sandbox`, `RUNNER_KVM`); `compute-conformance` on
  `target-node` with `engine: microvm`; the `edge` suite gains E-M1 (machine upstream).
- **Security:** H30's isolation probes from inside a guest; planted-secret scans of host disks, the suspend area's
  backing file, templates and the store, each with a control. **Load** (`ever-one loadtest machines`, nightly on the
  KVM tier, results kept as JSON per commit): start budgets (A-H58-3), density (A-H58-20), placement p99.

## 7. Phases

1. Contracts, schema, plugin skeleton, fakes, the kit on `engine_fake` (A-H58-1, 2 partly). 2. The Firecracker engine:
bundle, probe, jail, root device, `ever-init`, guest API (A-H58-2, 8). 3. Lifecycle on one host (A-H58-4…7).
4. Network, services, the egress hook, identity (A-H58-15, 18). 5. Machines as an engine of resources; suspend and
resume (A-H58-9, 16). 6. Snapshots, the store, templates, fork (A-H58-10…12). 7. Placement, density, move, drain,
standby, peer fetch (A-H58-13, 14). 8. The `container` engine (A-H58-17). 9. Meters, quotas, bundle rollout, surfaces,
console, benchmarks, docs `docs/platform/machines.md`, `docs/self-hosting/machine-hosts.md` (A-H58-3, 19…22).
