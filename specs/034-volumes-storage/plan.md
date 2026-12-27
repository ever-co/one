# Plan H13: volumes and storage

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data (`p_volumes`, migrations owned by the `volumes` plugin)

```sql
CREATE TABLE p_volumes.volumes (
  resource_id TEXT PRIMARY KEY,               -- res_… of kind 'volume' (H01); per-replica children use parent + replica
  parent_id TEXT REFERENCES p_volumes.volumes(resource_id), replica INT,
  workspace_id TEXT NOT NULL, target_id TEXT, node_target_id TEXT,   -- node_target_id set for node volumes
  driver TEXT NOT NULL CHECK (driver IN ('dir','image','pvc','fake')),
  pool TEXT, class TEXT, size_gib INT NOT NULL CHECK (size_gib BETWEEN 1 AND 16384),
  access TEXT NOT NULL CHECK (access IN ('exclusive','node','shared')),
  per_replica BOOLEAN NOT NULL DEFAULT false,
  encrypted BOOLEAN NOT NULL DEFAULT false, key_sealed TEXT, key_version INT NOT NULL DEFAULT 0,  -- sealed_columns
  io_limits JSONB, external_name TEXT,        -- engine volume or PVC name (ever-<id>, or the adopted name)
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','creating','available','locked','resizing',
    'snapshotting','restoring','moving','retained','deleting','deleted','failed')),
  used_bytes BIGINT, used_inodes BIGINT, used_at TIMESTAMPTZ, last_error TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_volumes.snapshots (
  id TEXT PRIMARY KEY,                        -- snap_<ulid>
  volume_id TEXT NOT NULL REFERENCES p_volumes.volumes(resource_id),
  kind TEXT NOT NULL CHECK (kind IN ('native','archive','csi')),
  location TEXT NOT NULL CHECK (location IN ('node','cluster','storage')), location_ref TEXT NOT NULL,
  size_bytes BIGINT, consistency TEXT NOT NULL DEFAULT 'crash' CHECK (consistency IN ('crash','app')),
  reason TEXT NOT NULL CHECK (reason IN ('manual','pre-grow','pre-restore','pre-move','pre-reset','pre-release')),
  manual BOOLEAN NOT NULL, state TEXT NOT NULL, key_version INT,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ
);
CREATE TABLE p_volumes.transfers (
  id TEXT PRIMARY KEY,                        -- xfer_<ulid>
  volume_id TEXT NOT NULL, program_id TEXT, mode TEXT NOT NULL CHECK (mode IN ('move','clone','restore','export')),
  source_target TEXT NOT NULL, dest_target TEXT NOT NULL, dest_volume_id TEXT,
  ticket_hash TEXT NOT NULL, ticket_expires_at TIMESTAMPTZ NOT NULL, ticket_used_at TIMESTAMPTZ,
  path TEXT CHECK (path IN ('direct','relay')), pass INT NOT NULL DEFAULT 0,
  bytes_total BIGINT, bytes_done BIGINT NOT NULL DEFAULT 0, files_total BIGINT, files_done BIGINT NOT NULL DEFAULT 0,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ, outcome TEXT
);
CREATE TABLE p_volumes.pools (
  target_id TEXT NOT NULL, name TEXT NOT NULL, path TEXT NOT NULL, fs_type TEXT,
  capacity_bytes BIGINT, free_bytes BIGINT, reflink BOOLEAN, project_quota BOOLEAN,
  is_default BOOLEAN NOT NULL DEFAULT false, reported_at TIMESTAMPTZ, PRIMARY KEY (target_id, name)
);
CREATE TABLE p_volumes.mounts (               -- derived index of current releases, for "who uses this volume"
  volume_id TEXT NOT NULL, consumer_resource_id TEXT NOT NULL, process TEXT NOT NULL, path TEXT NOT NULL,
  read_only BOOLEAN NOT NULL, release_id TEXT NOT NULL, PRIMARY KEY (volume_id, consumer_resource_id, process, path)
);
```

Tickets are stored as SHA-256 only (the secret goes to the two agents once). `sealed_columns`: `volumes.key_sealed`
(associated data `volumes:<id>:<key_version>`), so `ever-one reseal` re-seals keys with the ring.

## 2. Contracts

- `deploy::workload`: `WorkloadVolume::{Named, Bind, File, Tmpfs}`, `FileItem`, `Mount`; validation (absolute paths, no
  mount over `/`, `/proc`, `/sys`, `/dev`; unique paths per process; `sub_path` relative without `..`).
- `deploy::volume_target`: `trait VolumeTarget { fn capabilities(..); async fn inspect, snapshot(SnapshotSpec),
  restore(RestoreSpec), delete_snapshot, stream_out(StreamSpec) -> StreamHandle, stream_in(StreamSpec, ticket),
  locate -> VolumeLocation, rekey(old, new), reencrypt(rate), delete }`; registry `VolumeTargets` keyed by
  `TargetKind`; `TargetError` reused.
- `node-proto` (additive): `volume.*` commands of spec §4 with `key_lease` (the agent asks One for a key by volume id;
  answered only for volumes placed on that node), `transfer.listen|connect|relay` frames; `volume.locate`. (`files.*` are H18's.)
- `deploy::workload_target::Capabilities` keys: `volume_drivers[]`, `volume_io_limits`, `volume_encryption`,
  `bind_mounts` (H07 adds the Kubernetes ones: `storage_classes[]`, `rwx_classes[]`, `volume_snapshots`,
  `volume_expansion`).

## 3. Agent (`crates/runner-agent`, module `volumes`)

| Part | What |
|---|---|
| `drivers::dir` | create dir under pool, XFS project quota when `project_quota`, engine volume with `local` driver `o=bind` |
| `drivers::image` | `fallocate`-free sparse file (`truncate`), `cryptsetup luksFormat --type luks2 --key-file -` (stdin), `losetup`, `mkfs.ext4`, mount; grow; open/close; `fsfreeze` |
| `helper` | one-shot privileged container (`volume-helper <op> <json>`), exit code + JSON result; the binary packaging calls the same code in-process |
| `pools` | discover data root + registered paths; `statfs`, reflink probe (`FICLONE` on a temp file), project-quota probe |
| `usage` | every 5 min `statvfs` per mounted volume; events at thresholds |
| `snapshot` | reflink copy (`FICLONE`) with freeze, else tar.zst archive into `<pool>/.snapshots/<snap>` |
| `transfer` | tar.zst writer/reader with per-file SHA-256 and trailer manifest; mTLS listener on an allocated L4 port (firewall rule for the peer only, removed after); client; relay over the link (`transfer.relay` frames, 1 MiB each, bounded queue) |
| `locate` | the volume's engine name or mount point, consumer mounts, owner uid and state for H18; temporary open/close of an unattached `image` volume |

## 4. Programs (H02)

| Program | Group / conflict | Steps |
|---|---|---|
| (create, grow) | — | through H03 `deployments.rollout` on the volume resource; the node adapter puts the volume in the node desired state; Kubernetes renders the PVC; grow is `update-in-place` |
| `volumes.snapshot` | `volume-lifecycle` / Queue | `hooks_pre?` → `snapshot` → `hooks_post?` → `record` → `expire_old` |
| `volumes.restore` | `volume-lifecycle` / Refuse | `snapshot (pre-restore)` → `stop_consumers` (H03 stop) → `restore` → `start_consumers` → `report` |
| `volumes.move` | `volume-lifecycle` / Refuse | spec decision 28 steps; child of `deployments.rollout` when the consumer's placement changes |
| `volumes.clone` | `volume-lifecycle` / Queue | `snapshot?` → `create_dest` → `ticket` → `pass_1` → `verify` → `report` |
| `volumes.rekey` / `volumes.reencrypt` | `volume-lifecycle` / Refuse | `new_key` (seal, version+1) → `apply` (agent) → `verify_open` → `retire_old` |
| `volumes.reset` | `volume-lifecycle` / Refuse | `confirm` (typed name in input) → `snapshot` → `stop_consumers` → `wipe` → `start_consumers` |
| `volumes.adopt` | `volume-lifecycle` / Refuse | `inspect` → `confirm` (NeedsHuman) → `label` → `create_row` |
| `volumes.destroy` | `volume-lifecycle` / Supersede others | `export_or_confirm` (H01 decision 11) → `delete_snapshots` (node/cluster only) → `delete_data` → `tombstone_purge` |
| `volumes.reconcile` | reconcile, 5 min | inspect, usage, lock state, orphan report (labelled engine volumes or PVCs with no row: reported, never deleted), retained-source and snapshot expiry |

## 5. Kubernetes side (`kubernetes` plugin, uses H07's crates)

`k8s-render` `ExtraObjects` for PVCs (`ever-<id>`, labels, `one.ever.co/retain=true`, class, access, size) and
StatefulSet `volumeClaimTemplates` names; adapter `VolumeTarget`: `inspect` (PVC + PV + `df` via helper or exec),
`snapshot` (VolumeSnapshot + wait `readyToUse`), `restore` (new PVC with `dataSource`; same-volume restore = new PVC,
swap the consumer's claim, old PVC retained as a snapshot-like source for 7 days), `locate` (PVC, namespace, node of
the consumer pod), `stream_*` via helper pods (`ever-one-volume-helper`, the exec channel carries the stream), the PV
reclaim patch after bind, `delete` (PVC, then PV).

## 6. Frontend (`packages/plugins/volumes`)

Volume page (size and usage bar, driver, node or class, encryption and key version, state, consumers from
`p_volumes.mounts`, snapshots list with restore/clone/delete, move dialog with node picker and the pass progress, reset
with typed confirmation, "Browse files" link into H18's page), attach dialog on a resource's Storage tab (pick or
create a volume, path, read-only), storage pools tab on the server page. Live on topic `volumes` and `programs`.

## 7. Tests

Unit: workload volume validation, path normalisation (fuzzed), stream format round trips (property test with
deletions), ticket checks. Agent: drivers against a loop-capable `node-sandbox`, fake clock for retention. Integration
(real Postgres): programs on `deploy-fake` with crash injection; sealed key at-rest proof. Sandboxes: conformance
module on `node-sandbox` (Debian + Docker, Fedora + Podman; `dir` and `image`) and `kube-sandbox` (local-path,
csi-hostpath with snapshots); `fio` for IO limits; marker scans for encryption and secret files.

## 8. Phases

1. Contracts (`WorkloadVolume`, `VolumeTarget`), `volumes` plugin skeleton, `volume` kind, fake target (A-H13-2, 11).
2. Node `dir` driver, pools, usage, bind/tmpfs/file mounts (A-H13-1 partial, 8, 9, 13).
3. `image` driver, LUKS2, key lease, lock/unlock, rekey/reencrypt, IO limits (A-H13-3, 4, 5, 16).
4. Snapshots, restore, reset, delete gate (A-H13-13, 14).
5. Transfers: move and clone, direct and relay (A-H13-6, 7).
6. Kubernetes: PVCs, protection, expansion, VolumeSnapshots, helpers, per-replica (A-H13-1, 10, 15).
7. `locate` hooks, surfaces, console, docs (`docs/platform/volumes.md`) (A-H13-12, 17).
