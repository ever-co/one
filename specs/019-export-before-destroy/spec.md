# Spec 019: Export before destroy on every backend — exports, verification, hand-over, retention, wipe

**The rules this spec enforces:**

- **The standing export-before-destroy exemption.** Agent instance machines (Hetzner agent servers, per-tenant
  Kubernetes sandboxes, Proxmox agent VMs) are product cattle: the provisioner may destroy them at engagement end or
  after 72 h hibernation **only after a verified workspace export** to object storage, kept for the client's
  retention period, with the audit record.
- **Retention** after offboarding is a **per-engagement client setting, 7–180 days, default 30**; then wipe (keys
  deleted, resources verified gone); meter and ledger records are kept per statute.
- Ever One **fully stream-decrypts and `tar -t`s** every export, matches file count and bytes to the manifest,
  computes its own checksum, and only then emits `export.verified`; destroy is refused without it.
- Customer hand-over: the export is **re-encrypted to the customer's age public key** registered in Ever Ops at
  activation (fallback: an Ever Ops-held key, decrypt-on-download, 72 h link, audited).
- Ever One **enforces `retention_until` + 7-day grace** itself (unless `legal_hold`), independent of Ever Ops' job.
- Archive-destroys inside the retention window in prod take **two `approval_refs`**.

Spec 018's destroy, live hibernate and archive destroy wait on this spec's export gate. Acceptance: a destroy without
`export.verified` is refused; a corrupted chunk anywhere fails verification; the export restores into a fresh
instance and decrypts with the customer's key; an export past `retention_until` + 7 days is wiped by Ever One with
Ever Ops' job switched off; a single approval cannot destroy inside the window; the audit record names the export.
**No cloud resources**: object storage, OpenBao and the providers are doubles; live runs against cloud resources
are outside this spec.

**Parents:**
- [`provisioning-spec.md`](../ever-one-platform/specs/provisioning-spec.md) (PS) A12, §2A.3 (exports, `:handover`,
  legal hold, `:wipe`, `:destroy`), §2A.4 (`export.*`, `wipe.completed`), §3.2, §7.4 H0–H1, §7.6, §7.8, §8.4–§8.5,
  §12 AT-11, AT-13, AT-28;
- [`instance-agent-spec.md`](../ever-one-platform/specs/instance-agent-spec.md) (IA) §3.5 (a revoked machine is exported
  by hand), §4.2 (`archive` lease item, export upload URLs), §8 (`archiving`, retention), §13.3 step 7;
- [spec 015](../015-agent-machines-v0/spec.md) decisions 20 and 22 (the export gate slot that refuses until this spec's gate is registered),
  [spec 016](../016-agent-runtime-v0/spec.md) (the runtime and its commands), [spec 018](../018-provisioner-v1/spec.md)
  decisions 4, 8, 11, 18, 20, 26 (keys kept for the export and the wipe, hibernation, the 72 h timer, the
  conformance split);
- constitution I (a fake beside every provider), II (permissive licences), VI–VIII, X, XII.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The export format, once**: tar → zstd → age (X25519), with `pack`, `verify`, `reencrypt`, `unpack` and the manifest; the runtime, the provisioner, `platform-fake` and the conformance suite all use this one crate, so producer and verifier cannot drift | new T1 crate `crates/contracts/workspace-export` (`ever-one-workspace-export`) |
| **Exports** on the Provisioner API: `POST /v1/machines/{id}/exports` (a presigned multipart upload into Ever One's archive bucket), `:complete` (Ever One completes the upload and **verifies the whole object itself**), `GET /v1/exports/{id}`, `GET /v1/instances/{id}/exports`, `:handover` (re-encryption to an age key, never plaintext) | `provisioner::exports` |
| **The real export gate** in the `ExportGates` slot: hibernate and archive destroy on every backend pass only with a verified export of the instance opened in the machine's last running period | `provisioner::exports::ArchiveGate` |
| **Legal hold**, **`:wipe`** (delete every object version, crypto-shred the keys, verify, a signed `WipeReport`) and **Ever One's own retention** (`exports.retention`: `retention_until` + 7 days, unless a hold) | `provisioner::{exports, wipe}` |
| **Object storage seam** `ArchiveStore`: `s3` (SigV4, presigned multipart, versions) and its fake, an S3 double | `provisioner::archive`, `crates/provisioner-mocks` (`s3`) |
| **Archive keys** in the `Bao` seam: the per-instance age key pair (public recipient at `kv-instances/<id>/archive`, private identity at an Ever One-only path), crypto-shred, existence checks | `provisioner::bao` |
| **The runtime side**: `export_workspace` and `restore_workspace` commands, the `command.result` up frame, the `archive` lease item (`instance-proto` 1.2.0) | `crates/instance-agent`, `crates/contracts/instance-proto`, `crates/instance-fakes` |
| **Conformance**: `lifecycle.export_then_destroy` makes a real export; `platform-fake` verifies for real; the real service passes it | `platform-conformance`, `platform-fake` |

---

## 2. Decisions

### 2.1 The export format (PS §7.6)

1. **One crate** `ever-one-workspace-export` (T1: third-party dependencies only) defines the format and its four
   operations. The runtime packs and restores with it; the provisioner verifies and re-encrypts with it;
   `platform-fake` verifies with it; the conformance suite packs with it.
2. **Content**: a tar of the export roots `workspace/`, `work/`, `memory/` and `home-agent/` (on a machine:
   `/srv/workspace`, `/srv/work`, `/srv/memory`, `/srv/state/home-agent`; PS §8.1). Excluded at any depth: the
   directories `.cache/`, `.npm/`, `.cargo/registry/`, `.local/share/docker/` (decision 45), `node_modules/`,
   `target/`, `.next/`, `dist/`, and `*.log` files over 50 MB. `/srv/agent` is never a root. Regular files, directories and symbolic links (as links, never
   followed) are archived; sockets, FIFOs and devices are skipped and counted in the manifest's `skipped`. Entries
   are written in sorted order, so the same tree gives the same tar.
3. **Layers**: tar (GNU long names; regular files, directories and symbolic links only) → zstd (the pure-Rust `ruzstd` encoder at its fastest level; the
   producer's sink errors abort the stream instead of panicking) → **age v1** to one X25519 recipient (the `age`
   crate, MIT OR Apache-2.0). age's STREAM construction authenticates every 64 KiB chunk and the final-chunk flag,
   so truncation, reordering and a corrupted chunk anywhere fail decryption.
4. **The manifest** (`ExportManifest`, additive fields with defaults: platform-api contract **1.1.0**; Ever Ops'
   pinned 1.0.0 types still parse the answers): `file_count` (regular files), `bytes` (their plaintext sizes),
   `sha256_tar`, `sha256_ciphertext`, `git_heads` (`{root-relative repo path: HEAD}`), `skipped`, `format`
   (`tar+zstd+age/v1`). Ever One writes it as `manifest.json` next to the object once verified.

### 2.2 Exports on the Provisioner API (PS §2A.3, §7.6)

5. **`POST /v1/machines/{id}/exports`** `{reason, retention_days}` on a machine that is not `deleted`: reason one of
   `offboarding | hibernate | safety | incident | trial_end`; `retention_days` 7–180 (a `safety` export keeps
   7). Ever One makes sure the instance's archive key pair exists, starts a multipart upload at
   `<tenant>/<client or _>/<instance>/<UTC ts>-<export_id>.tar.zst.age` in the archive store that serves the
   machine's target, and answers `201 {export_id, upload {urls[], part_size, expires_at}, retention_until,
   recipient}`. `recipient` is the instance's age **public** key; the runtime reads the authoritative copy from
   `kv-instances/<id>/archive` (decision 25), the caller's copy serves `group:sec-admins`' break-glass export of a
   revoked machine (IA §3.5) and the tests. Part size 128 MiB (minimum 5 MiB), at most 256 part URLs (32 GiB),
   URLs valid 6 h: all configuration.
6. **`POST /v1/exports/{id}:complete`** `{manifest}`: Ever One lists the uploaded parts and **completes the
   multipart upload itself** (the caller never relays ETags), moves the export to `verifying` and answers
   `202 ExportView`. A second `:complete` of a verifying or verified export answers its current view; a failed
   export cannot be completed again (open a new one).
7. **Verification (E3) is Ever One's alone**, run as a job on the stream of the stored object, trusting nothing
   the runtime computed:
   1. the object exists and its size equals the bytes streamed (`object_missing`, `size`);
   2. Ever One's own SHA-256 of the ciphertext (and the manifest's, when given, must equal it: `sha256_ciphertext`);
   3. the whole object is decrypted with the instance's archive identity (`decrypt`), decompressed to the end
      (`decompress`) and read as a tar to the end — every header checksum valid, the end-of-archive marker present,
      nothing but zero padding after it (`tar`, `trailing_data`);
   4. the counted regular files and bytes equal the manifest's (`file_count`, `bytes`) and the SHA-256 of the tar
      equals `sha256_tar` (`sha256_tar`);
   5. Ever One records its own figures (`file_count`, `bytes`, `sha256_ciphertext`, `sha256_tar`) and emits
      `export.verified {export_id, file_count, bytes, sha256_ciphertext, sha256_tar, retention_until}`, or
      `export.failed {export_id, check}`.

   The provider-side `x-amz-checksum-sha256` comparison of PS §7.6 E3(1) is replaced by check 2: a multipart
   object carries only a composite checksum, and Ever One's own full-object hash is the stronger statement. A
   verification that does not finish within 10 min + 2 min per GB fails `timeout`. A `verifying` export whose
   process died is verified again by the job recovery.
8. **Reads**: `GET /v1/exports/{id}` and `GET /v1/instances/{id}/exports` (newest first) answer `ExportView` with
   the PS §7.6 fields (additive: `tenant_id`, `client_id`, `retention_days`, `grace_until`, `verified_at`,
   `manifest`, `handovers[]`); another caller's export is `404`.

### 2.3 The export gate (PS A12, §3.2, §7.4 H0)

9. **The real gate** replaces the default one, which refuses everything, in the `ExportGates` slot when an archive store
   is configured. An export qualifies for a machine when it is the caller's, of the machine's instance, `verified`, not
   wiped, and was **opened at or after the start of the machine's last running period** (a new column `running_since`,
   stamped when the machine enters `running`). The caller drains the runtime before it exports (PS §2A.5, §7.4 S2, §7.8
   D2), so an export opened in the last running period holds everything the machine wrote. This fits the PS §7.4 H0
   sequence (`:start`, export, `:stop`, `:hibernate`) and the §7.8 offboarding (drain, export, destroy); a machine
   started again after the export needs a new one. With no export named (the 72 h timer, spec 018 decision 11) the
   newest qualifying export is used.
10. **Every backend, one gate.** The gate, the hand-over, the wipe and the retention live in the provisioner, not in
    a backend, so Hetzner, Proxmox and Kubernetes share them; each backend also keeps refusing a destroy
    without an export reference (`rules::destroy_preconditions`, defence in depth). Proxmox and Kubernetes
    hibernation is a stop (spec 018 decision 20, PS §3.8), so there the gate guards the archive destroy only.
    Without an archive store the slot keeps refusing, so a misconfigured installation destroys nothing.
11. **The destroy audit row names the export**: `export_id`, Ever One's `verified_sha256_ciphertext`,
    `retention_until` (spec 015's `machine_destroy_audit`, unchanged), and `machine.destroyed {export_id,
    audit_id}`. Two distinct `approval_refs` for a prod archive destroy stay the rule of spec 015 (PS §3.2).

### 2.4 Hand-over (PS §7.8 D3)

12. **`POST /v1/exports/{id}:handover`** `{age_recipient, recipient_kind, ttl_h}` on a verified export:
    `recipient_kind` is `customer` (the key the customer registered in Ever Ops at activation), `caller_held`
    (Ever Ops' per-customer key, decrypted on download behind a 72 h audited link in Ever Ops) or **`restore`** (an
    ephemeral key a fresh instance generated, decision 16; an addition to PS §2A.3). `age_recipient` must parse as an
    age X25519 recipient; `ttl_h` is 1–72. Ever One answers `200 {handover_id, url, expires_at}` at once (the
    presigned GET of the copy) and re-encrypts in a job: it streams the verified object, decrypts the age layer with
    the instance identity and encrypts the same zstd stream to the recipient — **no plaintext object, no plaintext on
    disk** — then emits `export.handover_ready {export_id, handover_id, recipient_kind, expires_at}` (or
    `export.handover_failed`). Copies live under `<prefix>/handover/<handover_id>.tar.zst.age` and go with the wipe.
    Every hand-over is an audit row with the recipient's fingerprint (SHA-256 of the recipient string).

### 2.5 Legal hold, wipe and retention (PS §7.8, §8.5)

13. **`PUT /v1/instances/{id}/legal-hold`** `{legal_hold, reason, case_ref}` sets or lifts the hold for the caller's
    instance (audited; `200 {legal_hold, set_by, set_at}`). While it is set nothing is wiped by anyone. Lifting it
    restarts nothing: `retention_until` never moved.
14. **`POST /v1/instances/{id}:wipe`** `{approval_refs[]}`: `423 {legal_hold}` under a hold; `409 {machines_exist}`
    while a machine of the instance is not `deleted` (destroy first); before the newest export's `retention_until`,
    in prod, **two distinct `approval_refs`** (`423 {second_approval_required}`, early deletion). It answers `202`
    and runs an `instance.wipe` job: **W2** delete every object version and delete marker under the instance's
    prefix (exports, manifests, hand-overs); **W3** crypto-shred: OpenBao metadata delete of
    `kv-instances/<id>/volume`, `kv-instances/<id>/archive` and the archive identity, and the role and policy;
    **W5** verify what Ever One can see (§8.5: every machine and volume of the instance absent at its backend, zero
    object versions and delete markers under the prefix, the three keys and the role absent, the tailnet device
    absent) and sign a `WipeReport` (Ed25519 with the statement key, `key_id`). All checks pass → exports `wiped`,
    `wipe.completed {report, initiated_by: caller | retention}`; any check fails → `wipe.failed {report}` (a wipe is
    never reported as a partial success, PS §8.5) and the retention job tries again.
15. **Ever One enforces retention itself** (`exports.retention`, every `retention_interval_s`, default 24 h): for
    every (caller, instance) whose newest export's `retention_until` + `retention_grace_days` (7) has passed, with
    no hold, no live machine and no wipe yet, it runs the wipe with `initiated_by: retention` and the subject
    `system:retention` — whether or not Ever Ops' own timer ever calls `:wipe`.

### 2.6 Restore into a fresh instance

16. **Restore** (an export restores into a fresh instance): the fresh instance's runtime generates an age key
    pair **in memory** (`restore_workspace {phase: prepare}` answers its recipient), Ever Ops asks `:handover
    {recipient_kind: restore}` with it, and `restore_workspace {phase: fetch, url}` downloads the copy, decrypts and
    verifies it (the checks of decision 7, against the manifest Ever Ops passes), and unpacks it into the export roots
    (refusing roots that already hold files unless `overwrite`). The ephemeral identity never touches disk and is
    dropped after an hour or the fetch. No private archive identity ever leaves Ever One.

### 2.7 Object storage and keys

17. **`ArchiveStore` seam** with `s3` (any S3-compatible store: Hetzner Object Storage, MinIO, R2; SigV4 without an
    SDK; path-style or virtual-hosted) and its fake, the **S3 double** in `crates/provisioner-mocks` (multipart,
    presigned URL checks, versions and delete markers, embeddable). `archive.stores[]` each name the residency codes
    they serve; an export goes to the store serving the machine's target (a store with `"*"` serves the rest). The
    store's keys come from named environment variables; nothing else in Ever One can reach the bucket, and no caller
    credential can.
18. **Archive keys** (`Bao` seam): at `:issue-identity` and at the first export, Ever One generates the instance's
    age key pair; the public recipient goes to `kv-instances/<id>/archive` (field `recipient`), the private identity
    to `<archive_kv_mount>/data/<archive_path>/<id>` (defaults `kv`, `ever-one/<env>/archive-identities`), a path no
    instance role and no caller can read (PS §8.4). Both are written once (check-and-set); the private identity is
    read only for verification, hand-over and nothing else, and never logged.

### 2.8 Runtime and contract

19. **`instance-proto` 1.2.0** (additive): `COMMANDS` gains `export_workspace` (args `{export_id, upload {urls[],
    part_size, expires_at}, recipient}`) and `restore_workspace` (args `{restore_id, phase: prepare | fetch, url?,
    manifest?, overwrite?}`); a new durable up frame **`command.result`** `{nonce, command, ok, result, error}`
    answers a command; the lease item `archive` is readable from the secrets edge.
20. **The runtime's export** packs the export roots with the shared crate to the recipient it read from the secrets
    edge (it refuses when the controller's `recipient` differs), streams the ciphertext into the parts (each `PUT`
    retried twice), and answers `command.result {ok: true, result: {export_id, manifest}}`. Ever Ops then calls
    `:complete {manifest}`. One export at a time; a paused runtime still exports (the drain stopped the work, not the
    disk).
21. **Conformance**: `lifecycle.export_then_destroy` opens an export, packs a small tree with the shared crate to
    `recipient`, uploads it to `upload.urls`, completes it and waits for `export.verified`; a second export whose
    manifest under-counts its files must end `export.failed {check: file_count}` and its destroy must be refused;
    the destroy with the good export succeeds and `machine.destroyed` names it. `platform-fake` gains an upload
    endpoint for its URLs and verifies with the shared crate; the real service passes the case, so its skips are
    `tenant_owned_target` (tenant-owned targets, later work) and `inference_capture` (the inference gateway v1).

### 2.9 Settled choices

1. Ever One's own full-object SHA-256 replaces the provider's composite multipart checksum (decision 7).
2. `:handover` takes `recipient_kind: restore` (decision 16).
3. The export qualifies when opened in the machine's last running period (decision 9); the caller drains first.
4. `ExportCreated.recipient` given to the caller (a public key; decision 5).
5. Part size 128 MiB, 256 parts, URLs 6 h; retention sweep daily; grace 7 days.
6. Every export of an instance is kept until the instance's wipe; pruning superseded exports of a live instance is
   later work (decision 22).
7. The event list has `wipe.failed` beside `wipe.completed` (PS §2A.4).

### 2.10 Not in v1 (named)

22. Pruning superseded exports of a live instance; the filesystem archive store for self-hosting; export
    progress heartbeats (PS §7.6 E2; Ever Ops times the command); the Kubernetes CSI key shred `kv-csi/…` and the PVC
    checks of §8.5 (with the Kubernetes backend); Ever Ops' W1, W4 and W6 (memory repo, its rows, the customer e-mail); `:snapshot`
    root/forensic (spec 018 §2.6); event push (pull stays the recovery path).

### 2.11 Further rules

23. **The archive identities' location** is configured with the secrets backend (`bao.archive_mount`, default `kv`;
    `bao.archive_path`, default `ever-one/<env>/archive-identities`), next to the mounts it already names, not
    under `archive`.
24. **The gate is asked before the request's transaction**: the gate reads its own records, and a plugin's pool may
    hold a single connection, so asking inside the transaction can deadlock. The operation then checks that the machine has
    not started another running period since (`409 conflict {reason: changed}`, retryable).
25. **One installation, its own stores** (spec 018 decision 22 for targets): verification recovery, hand-over jobs,
    the retention sweep and wipe claims act only on exports kept in the installation's configured stores (or, for a
    wipe, on instances with machines on its targets). Two installations, or two test apps, may share a database.
26. **`:complete` before anything was uploaded** answers `422 {reason: nothing_uploaded}` and the export stays
    `pending`. A completion that reached the store before a database failure is recognised by the object's
    existence when the retry finds the upload gone.
27. **Infrastructure is not corruption**: a verification that cannot reach the store or the secrets backend is
    retried (lease back-off of a minute) up to five attempts, then fails `unavailable`; a hand-over that fails ends
    `export.handover_failed`.
28. Ever One uploads its own copies (hand-overs) in **16 MiB parts**.
29. **`platform-fake`** serves the export upload URLs and the hand-over downloads itself (`/_fake/archive/…`, with
    an unguessable `sig`); `spawn` and `serve` set `archive_base_url` to their own address, an embedding test that
    serves `router()` sets it.
30. The archive bucket carries an S3 lifecycle rule, set by the operator, that aborts incomplete multipart uploads
    after a day (an export opened and never completed leaves one).

### 2.12 Hostile input, races and fail-closed rules

31. **A hostile export cannot exhaust the verifier**: the tar is read **raw** — GNU long names and link targets are
    parsed with a 64 KiB cap, and every other entry type (PAX extensions, sparse files, hard links, devices, FIFOs:
    none of which the packer writes) is refused before its body is read; decompression is capped at 64× the
    ciphertext read so far plus 1 GiB; a timed-out verification cancels its download so the blocking reader ends;
    a verification is claimed at most five times, then ends `failed {unavailable}`.
32. **No presigned URL is stored**: the idempotency table keeps the answers of `POST …/exports` and `:handover`
    without their URLs; every answer, first or replayed, is presigned afresh from the row (the part URLs for a
    pending export, the copy's GET for the hand-over's remaining lifetime).
33. **A wipe never races the writers**: `:wipe` answers `409 exports_busy` while an export of the instance is being
    verified or handed over; `:handover` answers `409 wipe_running` while a wipe runs; a hand-over completes its copy
    and a verification writes `manifest.json` only if the export is still verified and no wipe runs. W2 also aborts
    every open multipart upload under the prefix, and W5 checks every configured store for versions **and** open
    uploads (at least one store must have been checked).
34. **Legal hold and wipes are serialised** by one per-instance lock: a hold is refused (`409 wipe_running`) while a
    wipe runs; the retention sweep takes the lock and re-reads the hold before it admits a wipe; the wipe job
    re-reads the hold before W3 and keeps the keys if a hold appeared.
35. **A wipe fails closed**: when its records cannot be read it deletes nothing and reports `wipe.failed`
    (`preconditions`). Hand-over and wipe jobs renew their leases every minute.
36. A store that refuses to complete an upload (a part smaller than the part size before the last, a missing part)
    ends the export `failed {upload}` with `422 upload_refused` instead of a retry loop.
37. **An empty export never opens the gate**: an export must contain the `workspace` root (`missing_root`
    otherwise): a machine whose `/srv` did not mount cannot produce a verified, empty export. A `safety` export
    keeps exactly 7 days. Failure details never name a file of the client's workspace.
38. The 72 h hibernation timer re-checks, under the tenant lock, that the machine's running periods did not change
    since the reconciler read it. SigV4 header auth must sign `host`, `x-amz-date` and `x-amz-content-sha256`. The
    S3 double and `platform-fake` take parts larger than 2 MiB; `platform-fake`'s gate follows the real one (no slack,
    the newest qualifying export when none is named, Hetzner-only hibernation gate). `platform-fake` still verifies
    synchronously and answers `verified` at once (a test double; callers poll either way).

### 2.13 The runtime's export and restore

39. **One workspace command at a time.** `export_workspace` and a restore `fetch` run off the supervisor's loop; a
    second one while either runs answers `busy`; `prepare` never waits for the slot. The command is marked handled in
    the same write that records it in flight, and the in-flight record is cleared in the same write as its
    `command.result`, so a runtime that restarts mid-command answers it `{ok: false, error: {code: interrupted}}`
    exactly once and Ever Ops issues it again (a fresh export: the old upload expires with its URLs). Refusals that
    need no I/O (`bad_args`, `no_recipient`, `recipient_mismatch`, `upload_expired`, `no_key`) answer at once and
    never hold the slot; a `bad_args` detail never echoes an argument's value (a presigned URL is a bearer
    credential). A task that dies still answers (`internal`). A runtime without export roots answers `unsupported`.
40. **One part in memory at a time**: the packer waits while a part uploads, and the retries share its buffer, so
    the memory an export takes does not grow with the workspace. `part_size` is 5 MiB–256 MiB (`bad_args` otherwise),
    and Ever One's `archive.part_size_mb` is 5–256 the same way (default 128, under the supervisor unit's
    `MemoryMax`). A `PUT` is tried three times (pauses 2 s, 4 s), each attempt with a 30-minute deadline; a `4xx`
    other than `408`/`429` is final (`upload`), a `403` after the URLs' expiry is `upload_expired`. The archive client
    has a 30 s connect timeout and no read timeout (a part's own deadline governs it); a download fails after 120 s
    without a byte. More ciphertext than `urls × part_size` is `too_large`, found when the next part would need a URL
    (the size is not known before the pack ends).
41. **The `archive` item is read with the others** on every renewal, best effort: a failure to read it never touches
    the inference lease (the last recipient is kept), and an item that disappears clears it. Its `recipient` must
    parse and equal the controller's, or the export is refused; without the item (an older installation) exports are
    refused `no_recipient` and nothing else changes.
42. **Restore.** A restore `fetch` needs the export's manifest (`bad_args` without it, or with another `format`) and
    an instance with no active task (`busy` otherwise); while it runs, task intake waits (`restoring`). It checks the
    targets before it downloads anything, then verifies against the manifest without `sha256_ciphertext` (a
    hand-over is the same payload under another recipient, so the counts and `sha256_tar` bind it to the export).
    It writes `workspace`, `work` and `home-agent`; `memory` is the client memory repo's checkout, which a fresh
    instance clones again and the harness user may not write (IA G1), so a restore reads past it. A fresh
    instance's home holds the image skeleton: Ever Ops restores with `overwrite: true`, which moves the skeleton
    aside (kept). The restore key is dropped once the copy was read, whatever the verdict, but kept when the
    download broke off, a target held files or the disk refused a write, so the controller can retry without a new
    hand-over; a timer drops it after the hour, and at most eight are held (a ninth `prepare` drops the oldest).
43. **`instance-proto` 1.2.0** adds the typed shapes beside the two commands: `ExportUpload`, `ExportWorkspaceArgs`,
    `ExportWorkspaceResult {export_id, manifest, parts, ciphertext_bytes}`, `WorkspaceManifest` (the format crate's
    `Manifest` on the wire; `sha256_ciphertext` and `format` may be absent, as in Ever One's `ExportManifest`),
    `RestoreWorkspaceArgs`, `RestoreWorkspaceResult`, `CommandResult`, `CommandError {code, detail}`. The runtime
    still accepts a 1.1 controller (it never sends either command). `git_heads` in an answer is capped at 48 KiB of
    JSON, so the answer always fits a frame; a manifest without some heads is valid.
44. **The workers run as the harness user.** On a VM the supervisor is `ever-agent`, which cannot read `agent`'s
    workspace and whose unit may not write it; the packing, the unpacking and the cleaning run as `agent` through the
    launcher (`ever-instance-agent workspace-pack`, `workspace-unpack`, `workspace-clean` in an
    `ever-harness@ws_<id>` unit, whose writable paths are the roots), the ciphertext crossing on stdout or stdin, the
    restore key as stdin's first line (never argv or the environment), each reporting one JSON line. The supervisor
    keeps the presigned URLs and the parts. In a pod (one uid) the direct launcher starts the same workers as
    children.
45. **Rootless Docker's data root** (`.local/share/docker`: images, containers and volumes, owned by sub-uids the
    packer cannot read) is excluded like `.cargo/registry`. Data kept only in a Docker volume is not in an export.
    A restore with `overwrite` leaves the data root of `home-agent` where it is, because Docker runs on it: it goes
    aside with the old `.local` and comes back as the last move of all. Only when the export has a file or a link in
    its place does it stay aside.
46. **A cut or changed stream is never a success.** The runtime hashes what it uploads and compares it with what the
    packer says it wrote, and answers only once the packer ended well: a packer that failed half-way, or a pipe cut
    short, leaves parts behind and no manifest. What the store keeps is checked by Ever One's verification of the
    whole object (decision 7), which alone makes an export `verified`.
47. **A restore is all or nothing.** The copy is unpacked into a staging directory `.restore-<16 hex>` (mode `0700`)
    inside each root and moved into place only after every check passed; the targets are checked again right before
    the moves (`target_not_empty` if files appeared), and a move that fails puts back what was moved. After any
    failure the staging directories are removed: no plaintext of a copy stays on the disk. A runtime that stopped
    mid-restore notes it in its state database and removes them at its next start; while that does not succeed the
    note stays and the alert `workspace.cleanup_failed` tells the operator. Staging directories are never exported.
    What was moved aside (`.before-restore-<16 hex>`) is never deleted by the runtime.
48. **A hostile copy cannot leave the roots or fill the disk.** Absolute paths, `..`, hard links, devices, FIFOs and
    any other entry type are refused; nothing is written through a symbolic link. A symbolic link whose target is
    outside the restored roots (a Python environment's `/usr/bin/python3`) is not created: it is counted in
    `links_left_out` of the answer, and the restore goes on. Writing stops as soon as the copy holds more files,
    bytes or entries than the manifest and the limit of 20 million entries allow (the packer has the same limit).
49. **Secrets and names stay out of the answers.** A presigned URL is used only over `https` (`http` only to this
    machine itself: a store beside the process in tests), redirects are not followed, and no URL, key or name of a
    workspace file is logged, put into an error or stored; an error of the file system is told by its kind.

---

## 3. Plugin and crate surface

- **`ever-one-workspace-export`** (new, T1): `pack`, `verify`, `reencrypt`, `unpack`, `generate_identity`,
  `Manifest`, `Figures`, `VerifyError {check}`; dependencies `tar`, `ruzstd`, `age`, `sha2`.
- **`provisioner`**: modules `archive` (the seam and `s3`), `exports` (routes, the verification and hand-over jobs,
  the gate), `wipe` (legal hold, `:wipe`, the report, `exports.retention`); migration
  `20261026100000_exports.sql` (`exports`, `export_handovers`, `instance_holds`, `wipe_reports`, machine column
  `running_since`); configuration `archive {stores[], part_size_mb, max_parts, upload_ttl_s, verify_timeout_s,
  verify_per_gb_s, retention_interval_s, retention_grace_days}` and `bao.{archive_mount, archive_path}`
  (decision 23).
- **`provisioner-api`**: the `ExportQuery` field `last_running_at` becomes `running_since` (the start of the last
  running period); the refusing gate stays the default when no store is configured.
- **`platform-api`** 1.1.0: additive fields (`ExportCreated.recipient`, `ExportManifest` fields, `ExportView` fields,
  `HandoverRequest.recipient_kind` value `restore`, `WipeReport`); the OpenAPI golden is regenerated.
- **`provisioner-mocks`**: the S3 double (`s3`), standalone on `:9553` beside the Hetzner and Proxmox doubles.
- **`instance-proto`** 1.2.0, **`instance-agent`** (`export` module, the commands, the `archive` item),
  **`instance-fakes`** (the bao-edge fake serves `archive`; the controller records `command.result`).
- **`platform-fake`**, **`platform-conformance`**: decision 21.

## 4. Acceptance criteria

| # | Criterion | Proof |
|---|---|---|
| A13-1 | **A destroy without `export.verified` is refused** on the Hetzner and Proxmox doubles: no export, a pending one, a failed one, another instance's, one opened before the machine's last running period; the hibernate the same; nothing is deleted | e2e |
| A13-2 | **A corrupted chunk anywhere fails verification**: a byte flipped in the first, a middle and the last chunk, a truncated object, trailing garbage, a manifest that under-counts files or bytes, a wrong `sha256_tar` — each ends `export.failed` with its check, and a first-chunk check alone would pass them | unit (crate) + e2e |
| A13-3 | **The export restores into a fresh instance** (restore hand-over, unpack, the tree identical and the excludes absent) **and decrypts with the customer's key**, not with the instance identity; no plaintext object exists in the bucket | e2e |
| A13-4 | **Ever One wipes on its own**: an export past `retention_until` + 7 days is wiped with no `:wipe` call (forced clock): `wipe.completed {initiated_by: retention}`, zero object versions, the keys and the role absent, the report verifies; with a legal hold neither path wipes and `:wipe` answers `423 legal_hold` | e2e |
| A13-5 | **A single approval cannot destroy inside the window** in prod (archive destroy `423 second_approval_required`), nor wipe before `retention_until` | e2e + unit |
| A13-6 | **The audit row names the export** (`export_id`, the verified ciphertext hash, `retention_until`) | e2e |
| A13-7 | Conformance: `lifecycle.export_then_destroy` passes on `platform-fake` and on the real service; the real service's skips are `tenant_owned_target` and `inference_capture` | e2e |
| A13-8 | The runtime's `export_workspace` and `restore_workspace` through the fake controller, the secrets-edge fake and the S3 double; `command.result` answers both | instance-agent tests |
| A13-9 | The `s3` client sends correct SigV4 (presigned and header-signed) and the double refuses a tampered or expired URL | unit |

## 6. Constitution check

I (the archive store has a real provider and a fake, the S3 double; the export format is one crate every side
shares), II (`age`, `tar`, `ruzstd` and `sha2` are MIT or Apache-2.0), VI (this spec), VII–VIII (a known-bad control
per check: each corruption, each refusal), X (agent machines are product cattle under the standing export-before-destroy
exemption; the code refuses every destroy the exemption does not cover), XII (no private identity, key or plaintext is logged,
stored in Postgres or written to the bucket).
