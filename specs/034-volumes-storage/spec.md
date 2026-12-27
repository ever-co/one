# Spec H13: Volumes and storage — persistent data for every workload, on nodes and on Kubernetes

**Parents:** [H01](../022-resource-model/spec.md) (the `volume` kind, `Workload.volumes[]`, `Process.mounts[]`, delete
with export), [H03](../024-compute-targets/spec.md) (capability `volumes`, placement, decision 11 "data-bearing kinds
refuse a move unless their spec provides the data move"), [H04](../025-node-agent/spec.md) (link, just-in-time secrets
on tmpfs), [H05](../026-node-runtime/spec.md) (node desired state, volume names `ever-<volume-id>`, bind
mounts BYO only), [H07](../028-kubernetes-targets/spec.md) (PVCs, StatefulSets, inventory protection),
[architecture](../hosting/01-target-architecture.md) §2 principle 6 ("a volume archive" is an export artefact).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Four volume kinds** in the workload spec: `named` (a `volume` resource), `bind` (BYO nodes), `file`, `tmpfs` | `crates/contracts/deploy::workload` (types) |
| **The `volume` resource kind**: size, class, access mode, per-replica, encryption, IO limits | new plugin `volumes` (`p_volumes`) |
| **`VolumeTarget`**: the operations that are not desired state (inspect, locate, snapshot, restore, stream, rekey, delete) | `crates/contracts/deploy::volume_target`, beside `WorkloadTarget` |
| **Node drivers** `dir` and `image` (sparse file + optional LUKS2), storage pools, usage, IO limits | agent `volumes` module; `target-node` |
| **Kubernetes**: PVCs, StorageClasses, expansion, VolumeSnapshots, helper pods, PV retention | `kubernetes` plugin (H07) |
| **Resize, snapshots, restore, move, clone, reset, adopt** as durable programs | `volumes` plugin (H02 programs) |
| **Encryption at rest** with per-volume keys delivered just in time | `volumes` + agent |
| **Hooks** for H18's file browser (`locate`, state gating) and H15's backups (`snapshot`, `stream_out`/`stream_in`) | `VolumeTarget` |

## 2. User scenarios

1. **Data survives everything (P1).** `api` mounts volume `data` (10 GiB) at `/var/lib/app` on node `fra-1`; data
   survives a container restart, a redeploy, an agent upgrade and a node reboot. *Test:* the volume module of
   `compute-conformance` on `node-sandbox` (both drivers) and `kube-sandbox`.
2. **Grow online (P1).** `data` grows from 10 to 20 GiB while `api` keeps serving; the process sees 20 GiB. *Test:*
   `image` driver and a PVC on an expandable class; `df` inside the container.
3. **Snapshot, break, restore (P1).** Before an upgrade a snapshot is taken automatically; the upgrade corrupts a file;
   "Restore snapshot" stops `api`, restores, starts it. *Test:* SHA-256 of every file equals the snapshot's.
4. **Move with its data (P1).** `api` moves from `fra-1` to `fra-2`; a live first pass copies 8 GiB while `api` serves;
   `api` stops; a second pass copies what changed; `api` starts on `fra-2`. Downtime ≈ the second pass. The source stays
   7 days. *Test:* checksums, measured downtime, source restorable.
5. **Encrypted on Ever-managed capacity (P1).** A platform-node volume is LUKS2; its image file holds no plaintext; after
   a reboot with the link down it stays `locked`, and unlocks when the link returns. *Test:* marker scan with an
   unencrypted volume as control.
6. **Config and secret files (P1).** `nginx.conf` (config, mode 0444) and `tls.key` (secret, uid 101, mode 0400) appear
   in the container; the key never touches the node's disk. *Test:* filesystem scan with a planted marker.
7. **Browse a volume (P2).** H18's file browser opens `data` (attached or not) by asking H13 where it lives; on an
   encrypted volume that is `locked` it refuses with the reason. *Test:* `locate` on every target and state.
8. **Kubernetes per-replica volumes (P2).** A 3-replica process with a per-replica volume runs as a StatefulSet, each
   replica with its own PVC; scaling to 4 adds one. *Test:* `kube-sandbox`.

## 3. Decisions

### 3.1 The model

1. **Volume kinds** (`WorkloadVolume`, serde, in the workload hash):
   - `Named { name, volume_id }`: a `volume` resource of the same environment;
   - `Bind { name, host_path, read_only }`: a host path, BYO nodes only;
   - `File { name, files: [{ path, source: config_ref | secret_ref | literal (≤ 4 KiB, non-secret), mode, uid, gid }] }`;
   - `Tmpfs { name, medium: memory | disk, size_mib (default 64) }`.
   `Process.mounts[] = { volume, path, read_only, sub_path }`. Named volumes are **always separate resources**, so
   redeploying, renaming or deleting a consumer never deletes data; bind, file and tmpfs live inline in the consumer.
2. **The `volume` resource** (H01 kind registered by `volumes`): `{ size_gib 1–16384, class, access: exclusive | node |
   shared (default node), per_replica, encrypted: false | true | required, io_limits { read_mbps, write_mbps,
   read_iops, write_iops }, backup (default true: H15's default policy covers it), content: generic | sqlite (a
   hint H15 uses for SQLite's online backup), adopt? }`. It compiles to `Workload { volumes: [Named] }` and is rolled
   out by H03's `deployments.rollout` (create, grow) like any resource. Operations that are not desired state go
   through `VolumeTarget` verbs, driven by `volumes.*` programs (§3.5–3.7).
3. **`VolumeTarget`** (async, object-safe; methods a target cannot do answer `Unsupported` and are false in
   `Capabilities`): `inspect` (state, size, used bytes, node, key version), `locate` (decision 31), `snapshot`,
   `restore`, `delete_snapshot`, `stream_out` (a snapshot or the live volume as a tar.zst stream with a manifest),
   `stream_in`, `rekey`, `reencrypt`, `delete` (data). Implemented by `target-node` (agent `volume.*` commands), the
   `kubernetes` adapter and `deploy-fake`; the `zero-runtime` target has none.
4. **Access modes and placement** (extends H03 decision 9): `exclusive` = one process, one replica (Kubernetes
   `ReadWriteOncePod`); `node` = any processes and replicas on the volume's node (`ReadWriteOnce`; H07 renders
   `Recreate`); `shared` = any node (`ReadWriteMany` classes only; refused on node targets: shared network volumes on
   nodes are a later spec, not H26, Q-H13-12). A consumer of a node volume must be placed on the volume's node;
   H26's scheduler treats it as a hard filter. Each refusal names the rule.
5. **Per-replica volumes** (`per_replica: true`): a template; replica `n` of the single consuming process gets
   `ever-<volume-id>-<n>`. Nodes: the agent creates each on the replica's first start. Kubernetes: H07's StatefulSet;
   the adapter pre-creates PVCs `<claim>-<statefulset>-<n>` for current replicas and adopts the ones the controller
   creates on scale-up. Scaling down never deletes a replica's volume (it is listed as "retained").

### 3.2 Volumes on nodes

6. **Drivers.** `dir`: a directory `<pool>/ever-<id>`; size enforced only when the pool supports XFS project quotas,
   else advisory. `image`: a sparse file
   `<pool>/ever-<id>.img` of the requested size, optionally LUKS2, ext4 inside (xfs optional), on a loop device,
   mounted at `/var/lib/ever-one/volumes/<id>`, `discard` on, weekly `fstrim`; hard size, IO limits, encryption.
   Default: `image` on platform targets and for every encrypted volume; `dir` otherwise. Both drivers expose the
   volume as the engine volume `ever-<id>` (local driver, `o=bind` to the directory or mount point, labelled per H05
   decision 4), so every engine-level user (H05 processes, H15 backup runs, H18's `ever-fs` helper) mounts it by name.
7. **Storage pools** per node: the engine's data root (`default`) plus paths the user registers
   (`/v1/volumes/storage-pools?target={id}`), each reported with filesystem, capacity, free space and features
   (`reflink`, `project_quota`). A volume's `class` names the pool on nodes and the StorageClass on Kubernetes (one
   field, two meanings); an unknown class is refused at placement.
8. **Privileged steps** (loop devices, cryptsetup, mkfs, fsfreeze, quotas) run in a one-shot helper container (the
   signed agent image, `volume-helper` mode, `--privileged`, `/dev` and the pool path mounted, one command, then exit),
   or directly in the binary packaging (H04 decision 1). The long-running agent stays unprivileged beyond the engine
   socket.
9. **Never deleted by apply.** A volume missing from a node's desired state is detached, never deleted; only
   `volume.delete` from `volumes.destroy` removes data (decision 33).
10. **Usage** is reported every 5 minutes (used bytes, inodes); events `volume.usage_high` at 80 % and `volume.full` at
    95 % (H17 notifies); a `dir` volume past its advisory size turns `degraded`.
11. **IO limits** (image driver; capability `volume_io_limits`) apply as engine device throttles on the loop device
    (`--device-read-bps`, `-write-bps`, `-read-iops`, `-write-iops`); platform targets take defaults from the offer.
12. **Bind mounts:** BYO nodes only (H05 Q-H05-3); refused on platform targets and on Kubernetes (PSA forbids hostPath;
    the refusal suggests a PVC). Any absolute path except a deny list (`/`, `/etc`, `/proc`, `/sys`, `/dev`, `/boot`,
    `/run`, `/var/run`, the engine's data root, `/var/lib/ever-one`, the engine socket); adding one writes an audit
    row `volumes.bind_mounted`.
13. **tmpfs:** `memory` counts against the process memory limit (size ≤ the limit); `disk` is scratch removed with the
    container (engine anonymous volume; Kubernetes `emptyDir` with `sizeLimit`).
14. **File mounts** are read-only and immutable per release, so rollback brings its files back. Nodes: non-secret files
    under `/var/lib/ever-one/files/<resource>/<config hash>/`; secret files in a per-container tmpfs
    `/run/ever-one/secrets/<container>/` (H04 decision 12), removed when the container stops. Kubernetes: immutable
    ConfigMap `<resource>-files-<hash8>` and Secret `<resource>-sfiles-<hash8>` (split under 900 KiB each; a file whose
    encoded size passes the object limit is refused at plan), projected with `items[].path` and `defaultMode`. Size
    limits are H09's (1 MiB per file, 16 MiB per resource; secret content arrives by H09's `config.lease`). H09 owns
    what a file's content is (config values, secrets, repository files at the release commit); H13 owns the mounting.

### 3.3 Volumes on Kubernetes

15. **One PVC per named volume**, `ever-<volume-id>` in the consumer's namespace, labelled `one.ever.co/volume=<id>`;
    StorageClass = `class` or the cluster default; access from decision 4 (`ReadWriteOncePod` needs Kubernetes ≥ 1.29,
    else `ReadWriteOnce`). `shared` needs a class in H07's `rwx_classes` (known RWX provisioners plus a per-cluster
    list). `WaitForFirstConsumer` classes bind on the first pod. Each class is shown with `replicated: yes | no |
    unknown` (known provisioners plus the per-cluster list), so a user picks local or replicated storage knowingly.
16. **Protection.** PVCs carry `one.ever.co/retain=true`; H07's prune and rollouts never delete them; after binding the
    adapter patches the PV's `persistentVolumeReclaimPolicy` to `Retain`. Only `volumes.destroy` deletes the PVC and then
    the PV.
17. **Expansion** patches `resources.requests.storage` when the class has `allowVolumeExpansion` (capability
    `volume_expansion`); otherwise grow is refused with the reason. **Snapshots** are `VolumeSnapshot` objects of a
    `VolumeSnapshotClass` for the driver (capability `volume_snapshots`); restore = a new PVC with `dataSource`.
18. **Helper pods** (`ever-one-volume-helper`, the agent image, non-root as the consumer's uid with `fsGroup`, read-only
    root, 5-minute deadline) mount a PVC for usage (`df`) and streams (H18 runs its own for files); on RWO volumes they
    are pinned to the consumer pod's node. Ownership is preserved only when uids match (differences reported);
    `baseline` namespaces (BYO relaxed) may run it as root with `CHOWN`, `FOWNER`, `DAC_OVERRIDE`.

### 3.4 Encryption at rest

19. **Nodes: LUKS2** (`aes-xts-plain64`, 512-bit) per volume with a random 64-byte key generated by One, stored
    sealed (`p_volumes.volumes.key_sealed`, a `sealed_columns` entry, associated data `volumes:<id>:<key version>`),
    the envelope pattern of `secrets-ever` (agent machines keep their LUKS keys in OpenBao, which a One install need
    not run). The agent asks for the key just in time over the link (One checks the volume is placed on that node),
    pipes it to `cryptsetup` on stdin, keeps nothing: never in argv, files, logs, events or program state.
20. **After a reboot without the link** an encrypted volume stays `locked` (condition `VolumeLocked`; its consumers wait)
    and unlocks within 30 s of the link's return. No offline key cache (Q-H13-2).
21. **Rotation.** One's seal keys rotate with `ever-one reseal` (exists; the sealed column re-seals). `volumes.rekey`
    replaces the LUKS key slot online (new key added, old removed). `volumes.reencrypt` re-encrypts the master key
    online (`cryptsetup reencrypt`, throttled to 50 MiB/s by default).
22. **Kubernetes** encryption is the StorageClass's: a class is "encrypted" when annotated `one.ever.co/encrypted=true`
    or listed per cluster; `encrypted: required` refuses other classes; `encrypted: true` on an unencrypted class warns.
23. **Defaults:** platform targets always encrypt (`required` forced); BYO nodes default to `false` with a workspace
    setting "encrypt new volumes" (Q-H13-1).

### 3.5 Resize, snapshots, restore, reset

24. **Grow only.** Grow is a spec change rolled out online (image: `truncate` + `losetup -c` + `cryptsetup resize` +
    `resize2fs`; dir: quota; PVC: expansion). Shrink is refused (copy into a smaller clone instead, decision 29).
25. **Snapshots** (`volumes.snapshot`): `native` (reflink copy of an image file, `fsfreeze` ≤ 10 s; or a CSI
    VolumeSnapshot), else `archive` (tar.zst of the content into the pool's `.snapshots/` directory). Consistency `crash`
    by default; `app` runs the volume's `hooks.pre_snapshot` / `post_snapshot` commands in a consumer (60 s timeout).
    Automatic snapshots precede grow, restore, move, reset and every release whose plan touches a consumer's mounts;
    they expire after 30 days; manual ones stay until deleted; at most 10 per volume (the oldest automatic one goes
    first; a full set of manual ones refuses a new snapshot).
26. **Restore** (`volumes.restore`): into the same volume (consumers stopped through H03, content replaced, consumers
    started) or into a new volume (a clone). Encrypted snapshots stay encrypted under the volume's key.
27. **Reset** (`volumes.reset`, the "fresh volume" redeploy option): snapshot, typed confirmation of the volume name,
    audit, wipe, restart consumers.

### 3.6 Moving and cloning

28. **`volumes.move`** (child of H03's placement move for a consumer with node volumes, or alone): `prepare` (target
    pool and free space, a new key when encrypted) → `ticket` → `pass_1` (live stream of every file) → `stop_consumers`
    → `pass_2` (files whose size, mtime or ctime changed, plus deletions, against the pass-1 manifest) → `verify`
    (SHA-256 per file) → `switch` (the volume row points at the new node; consumers placed there start) → `retain_source`
    (source detached, renamed `ever-<id>-moved-<ts>`, deleted after 7 days by a schedule) → `report`. A crash at any
    step resumes there (H02); a failed verify keeps consumers on the source.
29. **Clone** (`volumes.clone`, for H12's preview copies and for shrinking): `pass_1` from a snapshot into a new volume,
    no stop. Between target kinds (node ↔ Kubernetes, cluster ↔ cluster) both ends use the same stream through helper
    pods.
30. **Transfer.** Format: zstd-compressed tar, per-file SHA-256 manifest as trailer, verified while writing; the
    receiver acknowledges each verified file, so a broken connection resumes after the last acknowledged one. Path:
    over the WireGuard mesh when both nodes share a pool (H26), else direct agent-to-agent over mTLS with node
    certificates and a one-time ticket (`xfer_…`, 32-byte secret, 1 hour, bound to volume, source and destination;
    the receiver opens an H06 L4-range port for the sender's address only); when neither side can reach the other,
    through One's link, capped at 50 MiB/s per transfer and counted for H24. Progress events every 5 s.

### 3.7 Hooks, backups, lifecycle

31. **Hooks for H18's file browser** (H18 owns the API, the `ever-fs` helper, path safety, limits and permissions):
    `VolumeTarget::locate(volume) → VolumeLocation { target, node, engine_name | pvc, namespace, consumer mounts
    (resource, process, path), owner uid, state }`, and the environment's volume list including unattached ones. A
    volume that is `locked`, `moving`, `restoring` or `deleting` answers `locate` with that state so H18 refuses the
    session with the reason; an `image` volume that is not attached is opened (unlocked when encrypted) for the
    session's length and closed after. Usage after H18 writes shows in the next 5-minute report.
32. **Backups (H15):** H15 calls `snapshot` + `stream_out` (with H15's additive `encrypt_to` and `upload` fields, so
    plaintext never leaves the node) to write spec 019's format, and `stream_in` to restore into a new or stopped volume; schedules, retention, destinations, encryption and verification
    are H15's. H01's export before destroy uses the same stream.
33. **Delete:** the `volume` resource tombstone lasts 7 days (H01 decision 11); the data stays detached; restore brings it
    back attached. Purge runs `volumes.destroy`: export offered (spec 019 archive to storage) or the typed name recorded
    in the audit; then `VolumeTarget::delete` (node data, or PVC then PV); snapshots on the node go with it, exported
    ones stay.
34. **Adopt** (`volumes.adopt`, BYO nodes and clusters): an existing unlabelled engine volume or PVC becomes a `volume`
    resource after confirmation (labelled, never moved or wiped); Compose `external: true` volumes import this way.
35. **Volume status** (H01 phases): `pending` → `deploying` (creating) → `running` (available; condition `Attached` names
    consumers) / `degraded` (locked, full, advisory size passed) / `failed` / `deleting`; per-operation progress on the
    program timeline (H02).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/deploy` | T1 | `workload::{WorkloadVolume, Mount}`; `volume_target` (trait, `Snapshot`, `StreamTicket`, `VolumeLocation`); capability keys `volume_drivers[]`, `volume_io_limits`, `volume_encryption`, `bind_mounts` |
| `crates/plugins/volumes` | T4 | new: `volume` kind, `p_volumes`, programs, keys (sealed), file API, topic `volumes` |
| `crates/plugins/target-node` | T4 | volumes in the node desired state; `VolumeTarget` via agent commands |
| `crates/plugins/kubernetes` | T4 | PVC/StatefulSet rendering hooks (`k8s-render` `ExtraObjects`), `VolumeTarget` (snapshots, helpers, streams, PV retention) |
| `crates/contracts/node-proto` | T1 | `volume.create|open|close|resize|inspect|locate|snapshot|restore|stream_out|stream_in|rekey|reencrypt|delete`, `volume.key_lease` |
| `crates/runner-agent` | T2 | `volumes` module (drivers, pools, usage, IO limits), `volume-helper` mode, transfer client/server |
| `crates/plugins/deploy-fake` | T4 | in-memory `VolumeTarget` with fault profiles |
| `crates/compute-conformance` | T6 | `volumes` scenario module |
| `packages/plugins/volumes` | — | volume page (size, usage, node, snapshots, moves, encryption), attach dialog, storage pools tab |

## 5. Surfaces

Volumes are created, grown and deleted as resources (H01 `resources.*`). Actions added: `volumes.snapshot`,
`volumes.snapshot_delete`, `volumes.restore`, `volumes.clone`, `volumes.move`, `volumes.rekey`, `volumes.reencrypt`,
`volumes.reset`, `volumes.adopt`, `volumes.pools_register`. REST under `/v1/volumes/{id}` (`/snapshots`, `/restore`,
`/clone`, `/move`, `/rekey`, `/reencrypt`, `/reset`, `/location`), `/v1/volumes/storage-pools?target={id}`. CLI
`ever-one volumes list|get|snapshot|snapshots|restore|clone|move|rekey|reencrypt|reset|adopt|pools`. File contents are
H18's (`ever-one cp`, `console:files-read|files-write`). Permissions: `volumes:read` (metadata), `volumes:write`
(snapshot, clone), `volumes:manage` (restore, move, rekey, reencrypt, reset, adopt, pools; admins). Topic `volumes`:
`id, resource_id, state, size_gib, used_bytes, node, encrypted, locked, operation, progress, updated_at`.

## 6. Acceptance criteria

- **A-H13-1** The `volumes` conformance module passes on `target-node` (Docker and Podman; `dir` and `image`),
  `kubernetes` (local-path and csi-hostpath classes) and `workload-fake`: create, mount, persist across restart,
  redeploy, agent restart and reboot, grow, snapshot, restore, destroy.
- **A-H13-2** Redeploying or deleting a consumer never deletes a named volume (its data checksum is unchanged), while
  the consumer's inline `tmpfs` is gone (control).
- **A-H13-3** An encrypted image file contains no planted plaintext marker (the unencrypted volume contains it, control);
  the key never appears in `/proc/*/cmdline`, the node's files, logs, events or program state (planted key as control).
- **A-H13-4** An encrypted volume is `locked` after a reboot with the link down and opens within 30 s of reconnect.
- **A-H13-5** `rekey` and `reencrypt` keep every checksum; the old key no longer opens the volume, the new one does.
- **A-H13-6** `volumes.move`: checksums and deletions match; downtime ≤ the pass-2 time + 30 s; the source is
  restorable for 7 days then purged (fake clock); a crash at each step converges once (H02 harness).
- **A-H13-7** With the direct path blocked the transfer relays; a connection cut mid-pass resumes after the last
  acknowledged file (bytes re-sent ≤ one file); a reused, expired or wrongly bound ticket is refused.
- **A-H13-8** Bind mounts are refused on platform targets and Kubernetes; each deny-listed path is refused; an allowed
  BYO path is accepted with an audit row (control).
- **A-H13-9** File mounts have the declared content, mode and owner; secret files exist only on tmpfs (scan with a
  planted marker; a deliberately disk-written file as control); rollback brings back the previous files.
- **A-H13-10** H07 prune and rollouts never delete a PVC; the bound PV's reclaim policy is `Retain`; `volumes.destroy`
  removes PVC and PV after the grace period.
- **A-H13-11** Placement refusals (exclusive with 2 replicas, a node volume's consumer on another node, `shared` on a
  node target, RWX on a non-RWX class, unknown class) each name the rule; a valid placement passes (control).
- **A-H13-12** `locate` answers on every target for attached and unattached volumes; a `locked`, `moving`, `restoring`
  or `deleting` volume reports that state (H18 refuses; an `available` one opens, control); an unattached encrypted
  `image` volume opened for a session is closed afterwards.
- **A-H13-13** Usage events fire at 80 % and 95 % (fake fill); snapshot retention and automatic snapshots follow
  decision 25.
- **A-H13-14** Delete keeps the data for 7 days; restore re-attaches it; purge without export or recorded confirmation
  is refused.
- **A-H13-15** Per-replica volumes: 3 replicas → 3 volumes on nodes and 3 PVCs on Kubernetes; scale-up adds one;
  scale-down retains.
- **A-H13-16** IO limits on the `image` driver measured within 15 % (`fio` in the sandbox).
- **A-H13-17** Every action answers on REST, CLI, MCP and the console (surface-parity test).

## 8. Not in this spec

Backup schedules, destinations, retention, verification and One's own backup (H15); the file browser (API, helper,
limits, permissions) and terminal (H18); content of configuration files and secrets (H09); replicated node volumes
(later; until then H26 treats node-volume consumers as not recoverable on node loss); preview copies' lifecycle
(H12); database-native dumps and PITR (H14, H29); networked storage across node pools and cross-node `shared`
volumes (a later spec, not H26; Q-H13-12); creating CSI drivers and encrypted classes on clusters (H28); block
volumes for VMs and their encryption (H32); lazy-fetch moves (later: v1 moves copy in two verified passes, decision
28, Q-H31-2); object storage as a product (H34); host disk hygiene (SMART, encrypted swap) (H30); native
btrfs/ZFS snapshots of `dir` pools and NFS volume drivers (later); scheduled local snapshots (H15 policies with a local
destination); shrinking in place (never: clone to a smaller volume).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H13-1 | Encryption by default on BYO nodes | Off: `dir` driver; per-volume opt-in and a workspace setting; platform targets always encrypt. |
| Q-H13-2 | Unlocking encrypted volumes after a reboot while offline | No offline key cache; `locked` until the link returns. |
| Q-H13-3 | Shrinking a volume | Refused; clone into a smaller volume. |
| Q-H13-4 | How long a moved volume's source is kept | 7 days, detached and renamed. |
| Q-H13-5 | Snapshot retention | 10 per volume; automatic ones 30 days; manual until deleted. |
| Q-H13-6 | Storage pricing | Passed through at provider cost on Ever-managed capacity; free on BYO (the node fee covers it). |
| Q-H13-7 | Host paths BYO bind mounts may use | Any absolute path except decision 12's deny list, audited. |
| Q-H13-8 | Kubernetes object limits and H09's 1 MiB files | One object per file above 900 KiB; a file too large for an object is refused at plan. |
| Q-H13-9 | How RWX support is known on Kubernetes | Known RWX provisioners plus a per-cluster list. |
| Q-H13-10 | Transfer path and cap | Direct mTLS between agents; relay through One at 50 MiB/s when neither side is reachable. |
| Q-H13-11 | Backup of named volumes by default | On (`backup: true`): H15's default policy covers them; scratch-like data opts out. |
| Q-H13-12 | Shared (`ReadWriteMany`) volumes on node targets, and lazy-fetch moves | Not provided: `shared` is refused on node targets and H26 does not provide it; moves copy in two verified passes (decision 28), without lazy fetch (Q-H31-2). |

## 10. Constitution check

I (a `volumes` plugin; `VolumeTarget` in the `deploy` contract with node, Kubernetes and fake providers) ✓ · II (no new
linked dependency: cryptsetup, mkfs, fstrim and `fio` run as programs on hosts and in tests) ✓ · III (volumes export as
archives in spec 019's format; data is never deleted implicitly; keys sealed) ✓ · IV (usage and operation progress live;
file contents never through the outbox) ✓ · V (paged listings, bounded reads, throttled re-encryption) ✓ · VII
(conformance module with controls on every absence) ✓ · VIII (nothing new required to run One) ✓ · IX ✓ · X (no data
removed without export or confirmation) ✓ · XII ✓ · XIII (D-H0) ✓.
