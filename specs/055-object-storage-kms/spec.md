# Spec H34: Object storage and KMS — S3-compatible buckets and a key management service

**Parents:** [H05](../026-node-runtime/spec.md) (stacks on nodes), [H06](../027-edge-domains-tls/spec.md) (edge, TLS,
DNS-01 wildcards), [H04](../025-node-agent/spec.md) (the link), H14 (a dedicated PostgreSQL for the engine's
metadata), [H31](../052-virtual-machines/spec.md)/[H32](../053-networks-storage/spec.md)/[H33](../054-ci-runners/spec.md)
(consumers), H15/H29 (backup destinations, WAL archives), H24 (meters, quotas).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Object storage**: buckets, access keys, policies, versioning, lifecycle, CORS, object lock, presigned URLs | new plugin `objects` (`p_objects`) |
| **The S3 gateway** in Rust: SigV4 auth, tenancy, policies, encryption, rate limits, usage counting | One binary role `ever-one objects-gateway` (`s3s`, Apache-2.0) |
| **The storage engine behind the gateway**, swappable | `crates/contracts/objects` `ObjectEngine`; plugins `objects-seaweedfs` (default), `objects-rustfs`, `objects-external`, `objects-fake` |
| **`ObjectService`** for One's own plugins (buckets in the service workspace, scoped credentials, presign) | `crates/contracts/objects` |
| **KMS**: keys, versions, aliases, encrypt/decrypt, data keys, sign/verify, MAC, rotation, deletion, grants | new plugin `kms` (`p_kms`) |
| **Key roots**: One's seal ring (default), OpenBao transit (second), fake | `crates/contracts/kms` `KeyRoot`; plugin `kms-openbao` |
| **`Kms` slot** for plugins (H32 volume keys, the gateway's bucket keys) | `crates/contracts/kms` |
| **Meters** | `ObjectGibHours`; H32's `EgressBytes` |

## 2. User scenarios

1. **A bucket and any S3 client (P1).** `acme-assets` in `de-fsn-1`, an access key with read/write on it; the AWS CLI,
   rclone and an SDK put, get, list, range-read and upload 5 GiB in parts. *Test:* the S3 suite with three clients
   against the gateway on the fake engine, then SeaweedFS and RustFS in the sandbox.
2. **A browser upload (P1).** An app hands the browser a presigned PUT URL valid 15 minutes. *Test:* expiry and
   tampering refused.
3. **Versions and lifecycle (P1).** Noncurrent versions expire after 30 days; incomplete uploads are aborted after 7.
   *Test:* fake clock.
4. **Backups nobody can delete (P2).** Object lock in compliance mode for 30 days: deleting a locked version fails for
   everyone, staff included. *Test:* refusal matrix.
5. **Public assets (P2).** The bucket lifts its public access block and serves `public/*` anonymously.
6. **Encrypt a field (P1).** An app with an API key scoped `kms:use` encrypts with `kms_…`; after a rotation old
   ciphertext still decrypts; `re_encrypt` moves it to the new version; a disabled key refuses. *Test:* KMS suite.
7. **Volume keys under KMS (P1, with H32).** New VM volumes wrap under `alias/ever/volumes`; a rotation re-wraps them.
8. **Self-host (P2).** A self-hoster enables `objects` with `objects-external` pointing at their own S3-compatible
   store and `kms` with the ring root. *Test:* the suite against the fake as the external endpoint.

## 3. Decisions

### 3.1 Ownership

1. **Two plugins:** `objects` (schema `p_objects`; management routes `/v1/objects/…`; the S3 data plane on its own
   hostnames) and `kms` (`p_kms`, `/v1/kms/…`). `objects` uses keys only through the `Kms` slot; neither depends on
   the other. Other plugins reach buckets only through `ObjectService`.
2. **Gateways never connect to One's database.** They receive their configuration (buckets, policies, access keys
   with their secrets, bucket data keys) pushed over the H04 link as `objects.apply` (full state,
   generation-guarded; secrets as `Secret` fields, held in memory only).

### 3.2 Engine and licence

3. **No AGPL, SSPL or BSL object server in the product path.** Default engine **SeaweedFS** (Apache-2.0: masters,
   volume servers, filer; replication; erasure coding); second **RustFS** (Apache-2.0, Rust); `external` (any
   S3-compatible endpoint an operator brings — their choice, never shipped or operated by One); `fake` (in memory,
   grown from the `crates/provisioner-mocks` S3 double).
4. **The engine is private:** reachable only by gateways, with one service credential per location; customers never
   see engine names or credentials. Engines declare capabilities (versioning, conditional writes, metadata size);
   a bucket feature an engine lacks is refused at the API (H03's capabilities pattern).

### 3.3 Architecture

5. **The gateway** (stateless; `s3s` for the protocol, `crates/crypto::sigv4` shared with presigning): SigV4 header
   and query authentication (SigV2 refused), tenancy (a customer bucket maps to engine bucket `o-<bucket id>`),
   policy evaluation, encryption (decisions 18–19), quotas, rate limits, usage counting; bodies are streamed.
6. **A storage cluster per location:** ≥ 3 storage nodes (platform `node` targets labelled `ever.role=objects`, bare
   metal with data disks) run the engine as an H05 stack in the platform service workspace (H27 decision 5), plus
   ≥ 2 gateways behind H06's edge (TLS; wildcard certificates by DNS-01). Engine disks are bind mounts `/srv/objects/disk<N>` — an exception to
   H05 Q-H05-3 granted only to service-workspace stacks on `ever.role=objects` nodes. The engine's metadata store is a
   dedicated H14 PostgreSQL on those nodes, never the fleet's shared Postgres. **Single-node mode** (one engine process,
   embedded metadata store, one copy, a "no redundancy" banner) serves small self-hosts.
7. **Durability:** two copies on different nodes for new data; volumes untouched for 7 days are erasure-coded (6 data
   + 3 parity) when the cluster has ≥ 9 nodes; a weekly scrub reports findings as events
   (`objects.scrub_findings`, staff). Stated per location.
8. **Endpoints:** `https://<location>.one-objects.ever.app` (path style) and `https://<bucket>.<location>.one-objects.ever.app`
   (virtual-hosted); self-host `ONE_OBJECTS_ZONE`. User content stays off `ever.co` (spec 001 D17) on the separate apex.
   The SigV4 region is the location id.
9. **Freshness:** pushed changes (a revoked key, a new policy) apply within 5 s while linked; with the link down a
   gateway serves its last configuration for up to 60 minutes (`objects.max_config_age`), then answers signed
   requests `503 SlowDown` until it resyncs; anonymous public reads continue.

### 3.4 The S3 API

10. **Supported:** ListBuckets, CreateBucket, DeleteBucket, HeadBucket, GetBucketLocation, Get/PutBucketVersioning,
    Get/Put/DeleteBucketLifecycleConfiguration, Get/Put/DeleteBucketCors, Get/Put/DeleteBucketPolicy (decision 15),
    Get/PutBucketEncryption, Get/PutObjectLockConfiguration, Get/Put/DeletePublicAccessBlock; PutObject (incl.
    `If-None-Match: *`), GetObject (ranges, conditional headers), HeadObject, DeleteObject, DeleteObjects, CopyObject,
    ListObjectsV2, ListObjects, ListObjectVersions, the multipart set (Create, UploadPart, UploadPartCopy, Complete,
    Abort, ListParts, ListMultipartUploads), Get/PutObjectRetention, Get/PutObjectLegalHold, Get/PutObjectTagging,
    presigned GET/PUT, browser POST uploads (P2). Anything else answers `501 NotImplemented`. **ACLs:** bucket owner
    enforced; ACL reads return owner `FULL_CONTROL`, grants are refused (`AccessControlListNotSupported`).
11. **Limits:** object 5 TiB; single PUT 5 GiB; parts 5 MiB–5 GiB, ≤ 10,000; key ≤ 1,024 bytes; user metadata ≤ 2 KiB;
    1,000 keys per list page and per DeleteObjects.

### 3.5 Buckets

12. **Names** 3–63 characters, lowercase, DNS-compatible, unique per installation; prefixes `ever-` and `one-`
    reserved. A bucket belongs to one workspace and one location; ≤ 100 per workspace.
13. **Features:** versioning (off, enabled, suspended); lifecycle rules (expiration by days or date, noncurrent
    expiration, abort incomplete uploads, prefix and tag filters) run daily by one gateway per location, assigned by
    One; CORS; public access block (on by default); public read for listed prefixes (needs the block lifted); object
    lock (decision 16); default KMS key (decision 18); quotas (bytes, objects).
14. **Delete** needs an empty bucket (the S3 rule); `objects.buckets.purge` (console with the name typed back) empties
    and deletes it after 24 h, cancellable; locked versions block it.

### 3.6 Access

15. **Access keys:** id `EVER` + 16 base32 characters, secret of 40 characters shown once and sealed with the ring at
    rest (SigV4 verification needs it); scopes `(bucket | *, read | write | delete | list | admin, optional prefix)`;
    optional expiry; ≤ 50 per workspace; last use recorded. **Bucket policies** are a subset: effect allow/deny,
    principals = the workspace's access keys or `*` (public read only), actions `s3:Get*|Put*|Delete*|List*` on
    resources with prefix wildcards, conditions `aws:SourceIp` and `s3:prefix`; explicit deny wins, default deny.
    **Presigned URLs** last ≤ 7 days. **Scoped credentials** for plugins (`ObjectService::scoped_credentials(bucket,
    prefix, permissions, ttl ≤ 12 h)`) carry a session token bound to the scope.
16. **Object lock** needs versioning: governance mode (bypass with `objects:manage` and the bypass header),
    compliance mode (no bypass and no shortening, staff included), legal holds, a bucket default retention; enforced
    by the gateway (locked versions cannot be deleted, lifecycle skips them, purge is refused). A workspace deletion
    waits for its retentions to end (documented).

### 3.7 Encryption

17. **The engine stores ciphertext only:** the gateway encrypts every object before writing it. TLS 1.2+ at the edge;
    gateway → engine over the location's private network (H32 tunnels, or the storage nodes' H26 mesh).
18. **Construction:** a 16-byte file key per object; the payload uses the age payload format (ChaCha20-Poly1305
    STREAM, 64 KiB chunks, seekable; the `age` crate spec 019 already uses), so a range read decrypts only the chunks
    it touches; multipart parts are separate streams with per-part keys (HKDF-SHA256 of the file key and the part
    number) and the part layout is recorded at completion. The file key is wrapped by the bucket's **daily bucket data
    key** (AES-256-GCM), itself produced by KMS `generate_data_key` under the bucket's KMS key (default
    `alias/ever/objects` of the workspace, or a customer key with a visible grant), cached unwrapped in gateway memory
    ≤ 24 h and never written to disk. ETags are computed on plaintext (MD5, or the multipart form).
    `x-amz-server-side-encryption: aws:kms` with a key id selects a customer key; SSE-C (P2) uses the request's key
    instead of the bucket data key and never stores it.
19. **Crypto-shred:** deleting a bucket destroys its bucket data keys; disabling its KMS key makes its objects
    unreadable (stated in the console).

### 3.8 Metering and integration

20. **Meters** (at cost, spec 001 D18): `ObjectGibHours` (`object_gib_hours`) = stored plaintext bytes of all versions
    and incomplete parts, sampled hourly from gateway counters and reconciled daily with the engine; `EgressBytes` (H32)
    for bytes served outside the location. Requests, ingress and lifecycle work are never charged. Price = the storage
    nodes' monthly price ÷ usable GiB after replication ÷ 730 h (Q-H34-4). Rate limits are abuse controls, not billing:
    1,000 requests/s per bucket, 3,000 per access key, bursts ×2.
21. **Quotas** (H24 slot): 100 buckets and 1 TiB per workspace by default.
22. **`ObjectService`**: `create_bucket(owner, spec)`, `scoped_credentials`, `presign`, `usage`. Consumers: H31 image
    store, H32 snapshot archives, H33 caches, H15 backup destinations, H29 WAL archives (lifecycle rules give their
    retention). One's own `storage-s3` can point at the gateway with a service-workspace key; the `storage` contract
    conformance suite runs against it.

### 3.9 KMS keys and operations

23. **Keys** `kms_<ulid>`, workspace-scoped, with aliases `alias/<name>` (`alias/ever/*` reserved for platform-managed
    keys). Purposes: `encrypt` (AES-256-GCM, default), `sign` (Ed25519; ECDSA P-256 with SHA-256), `mac`
    (HMAC-SHA256). Versions: one primary for new operations; older enabled versions decrypt and verify. Key states
    `enabled | disabled | deletion_scheduled | deleted`; version states `enabled | disabled | destroy_scheduled |
    destroyed`.
24. **Operations** (REST `/v1/kms/keys/{id}:encrypt` and the `Kms` slot in process): `encrypt` (≤ 64 KiB, optional
    encryption context as AAD), `decrypt`, `re_encrypt` (to the primary version without returning plaintext),
    `generate_data_key` (32 bytes, plaintext + wrapped) and its `without_plaintext` form, `sign`/`verify` (message
    ≤ 64 KiB or digest), `mac`/`verify_mac`, `public_key` (PEM). Ciphertext is a versioned envelope `CLK1 | key id |
    version | nonce | ciphertext+tag` (base64 in JSON), so decrypt finds its key and version.
25. **Rotation:** automatic for `encrypt` and `mac` keys (default every 365 days, 30–730 or off) and manual at any
    time; asymmetric keys get new versions only explicitly. Consumers react to `kms.key_rotated` (H32
    `volumes.rewrap`, the gateway's bucket data keys).
26. **Deletion:** `schedule_deletion` with a waiting period of 7–30 days (default 30), cancellable; then the material is
    destroyed and every ciphertext under the key is unreadable for ever. Versions likewise. `alias/ever/*` keys cannot
    be scheduled while a volume or bucket uses them.

### 3.10 Root of trust, access, audit

27. **`KeyRoot` providers** hold or wrap the material: `ring` (default, built into `kms`: each version sealed by One's
    seal ring `ONE_SEAL_KEYS`, AAD `kms:<workspace>:<key>:<version>`, a `sealed_columns` entry so `ever-one reseal`
    re-wraps it; plaintext only in process memory, zeroized, cached ≤ 5 min) and `kms-openbao` (material never leaves
    OpenBao: each version is a transit key version `ever-kms-<key>`, operations proxied to the transit engine; token or
    Kubernetes auth as `secrets-openbao`); `fake` for tests. The root is an installation setting.
28. **The seal ring itself under a root** (H09 hands "a KMS for the seal key ring" to this spec): an installation may
    set `ONE_SEAL_KEYS_WRAPPED` (the ring encrypted by an OpenBao transit key) with `ONE_SEAL_UNWRAP=openbao:<transit
    key>`; `crates/server` unwraps it at boot, before any plugin starts, holds it only in memory and refuses to boot
    when the unwrap fails. Without it the ring stays an environment secret.
29. **BYOK import (P2):** `import_params` returns a one-time age X25519 recipient (24 h); the customer encrypts 32
    bytes of material to it with any age tool; `import` unwraps and seals it. Imported keys never auto-rotate and their
    material cannot be read back.
30. **Access:** `kms:read` (metadata), `kms:manage` (create, rotate, disable, delete, grants), `kms:use` (crypto).
    Using a key needs `kms:use` **and** workspace admin or a **grant** `(grantee: account | API key | plugin,
    operations, context constraints, expires_at)`. `alias/ever/*` keys serve only their plugins (`vms`, `objects`),
    never people or API keys (no confused deputy).
31. **Audit:** management operations write audit rows; crypto operations are counted hourly per (key, version,
    principal, operation, outcome), plus one audit row per principal, key and day for the first use — never plaintext
    or ciphertext.
32. **Limits and budget:** 1,000 crypto operations/s per workspace (burst 2,000; `429` beyond); p99 ≤ 10 ms for the
    ring root on the seeded corpus. **KMS is not metered** (keys and operations are not time; quotas: 100 keys).

### 3.11 Surfaces

33. **Actions:** `objects.buckets.create|update|delete|purge`, `objects.keys.create|update|revoke`,
    `objects.policies.put|delete`, `objects.lifecycle.put`, `objects.lock.put`, `objects.cors.put`;
    `kms.keys.create|update|rotate|enable|disable|schedule_deletion|cancel_deletion|import`, `kms.aliases.put|delete`,
    `kms.grants.create|revoke`, `kms.encrypt|decrypt|re_encrypt|generate_data_key|sign|verify|mac`. Permissions
    `objects:read|write|manage`, `kms:read|use|manage`. Topics `objects` (`id, name, location, bytes, objects,
    updated_at`) and `kms` (`id, alias, state, primary_version`). Console: buckets (with a small-file browser using
    presigned URLs), access keys, KMS keys and grants.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/objects` | T4 | new: `p_objects`, buckets, keys, policies, lifecycle assignment, usage, `objects.apply` |
| `crates/contracts/objects` | T1 | new: `ObjectEngine`, `ObjectService`, policy types, capabilities |
| `crates/plugins/objects-{seaweedfs,rustfs,external,fake}` | T4 | engine providers (stack definitions for operated engines) |
| `crates/objects-gateway` | T2 | new: the gateway library (`s3s`, encryption, policy engine), run by `ever-one objects-gateway` |
| `crates/plugins/kms` | T4 | new: `p_kms`, keys, versions, grants, operations, rotation and deletion schedules |
| `crates/contracts/kms` | T1 | new: `Kms` slot, `KeyRoot`, envelope format |
| `crates/plugins/kms-openbao` | T4 | new: OpenBao transit root |
| `crates/contracts/billing` | T1 | `ObjectGibHours` |
| `crates/server` | T5 | role `objects-gateway`; boot-time unwrap of `ONE_SEAL_KEYS_WRAPPED` |
| `packages/plugins/{objects,kms}` | — | buckets, access keys, KMS keys pages |

## 5. CLI

`ever-one bucket create|list|show|rm|purge|versioning|lifecycle|cors|lock|policy`, `ever-one objects-key
create|list|revoke`, `ever-one kms key create|list|show|rotate|disable|enable|delete|cancel-delete|import`, `ever-one
kms alias set|rm`, `ever-one kms grant add|rm`, `ever-one kms encrypt|decrypt|sign|verify` (stdin/stdout). Data
transfer uses any S3 client. `--json`; exit codes 0/1/2.

## 6. Acceptance criteria

- **A-H34-1** The S3 suite (AWS CLI v2, rclone, one SDK) covering every operation of decision 10 passes on the fake
  engine, SeaweedFS and RustFS; other operations answer 501.
- **A-H34-2** Cross-workspace matrix: a key of workspace A gets 403/404 on B's buckets for every operation (control:
  its own bucket works); a taken bucket name answers 409.
- **A-H34-3** A planted plaintext marker is absent from engine disks; range reads at random offsets equal the
  plaintext (property test); ETags equal the plaintext MD5 or multipart form.
- **A-H34-4** Versioning, lifecycle (fake clock), CORS, the public access block and public prefix reads (control: block
  on → 403).
- **A-H34-5** Compliance-mode locked versions cannot be deleted or shortened by anyone, staff included; purge is refused.
- **A-H34-6** Presigned URLs expire, refuse tampering and cap at 7 days.
- **A-H34-7** A revoked key is refused within 5 s while linked; with the link down signed requests work ≤ 60 min, then
  get 503; anonymous public reads continue.
- **A-H34-8** Killing one of three storage nodes during writes loses no acknowledged write; reads continue.
- **A-H34-9** `ObjectGibHours` is exact on the fake clock (versions and incomplete parts included); egress counts
  only traffic leaving the location.
- **A-H34-10** KMS round trips per algorithm; a context mismatch or tampered ciphertext fails; after rotation old
  ciphertext decrypts and new uses the primary; `re_encrypt` works; a disabled key refuses (control: enabled).
- **A-H34-11** Deletion waits its period, can be cancelled, and afterwards decrypt fails for ever; the sealed row and
  memory caches are gone.
- **A-H34-12** Key material and access-key secrets never appear in plaintext in the database, logs, events or responses
  (planted controls); `ever-one reseal` re-wraps KMS versions and access-key secrets.
- **A-H34-13** `kms:use` without a grant is refused for a non-admin; `alias/ever/*` keys are refused to people and API
  keys (control: the owning plugin succeeds).
- **A-H34-14** The OpenBao root passes the same KMS suite as the ring root (OpenBao dev server, a test-only tool).
- **A-H34-15** Ring-root KMS p99 ≤ 10 ms; the gateway adds ≤ 5 ms p99 to 4 KiB GETs and moves ≥ 500 MB/s per gateway
  on large objects (sandbox).
- **A-H34-16** The `storage` contract conformance passes with `storage-s3` pointed at the gateway.
- **A-H34-17** Every action is reachable on REST, CLI, MCP and console; topics carry only allow-listed fields.
- **A-H34-18** A wrapped seal ring unwraps at boot through the OpenBao dev server; a wrong transit key refuses the boot;
  the plain ring appears in no environment variable, file or log (control: the unwrapped ring opens existing rows).

## 8. Not in this spec

Cross-location replication; static sites from buckets (H06/H21 serve sites); bucket event notifications (H36);
S3 Select, inventory, analytics, storage classes and tiering, requester pays; IAM users and roles beyond access keys
and policies (H23); hardware security module roots and external key stores (later `KeyRoot` providers; the boot-time ring unwrap takes
OpenBao only in v1); RSA keys;
multi-location keys; a CDN.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H34-1 | Engine | SeaweedFS (Apache-2.0) default, RustFS (Apache-2.0) second; AGPL engines excluded. |
| Q-H34-2 | One's gateway in front, or the engine's own S3 endpoint | One's gateway: tenancy, KMS-rooted encryption, policies and metering stay engine-neutral. |
| Q-H34-3 | Endpoint domain | `<location>.one-objects.ever.app` and `<bucket>.<location>.one-objects.ever.app`. |
| Q-H34-4 | "At cost" for storage | Storage nodes' monthly price ÷ usable GiB ÷ 730 h. |
| Q-H34-5 | Redundancy | Two copies; 6+3 erasure coding for cold volumes when ≥ 9 nodes. |
| Q-H34-6 | Engine metadata store | A dedicated H14 PostgreSQL on the storage nodes, never the fleet's shared Postgres. |
| Q-H34-7 | A charge for KMS or requests | None; quotas and rate limits only. |
| Q-H34-8 | KMS root | The seal ring; OpenBao transit as an installation option. |
| Q-H34-9 | Automatic rotation | On, every 365 days. |
| Q-H34-10 | Gateway configuration age without a link | 60 minutes, then signed requests get 503. |
| Q-H34-11 | Bind mounts for engine disks (Q-H05-3) | Allowed for service-workspace stacks on `ever.role=objects` nodes only. |

## 10. Constitution check

I (two plugins; engines and key roots behind contracts, each with two real providers and a fake) ✓ · II (`s3s`,
`age`, `ring`, `hkdf` crates are Apache/MIT/ISC-family; SeaweedFS and RustFS are Apache-2.0 operated software; no AGPL
anywhere) ✓ · III (object content lives in the customer's buckets, never in One's database; keys sealed; billing by
time) ✓ · IV ✓ · V (decision 32 and A-H34-15 budgets) ✓ · VI ✓ · VII (three-client S3 suite; planted-secret
controls) ✓ · VIII (optional plugins; single-node mode) ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓.
