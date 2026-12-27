# Plan H34: object storage and KMS

Spec: [spec.md](spec.md). Constitution check: spec §10. Needs H04 (link), H05 (stacks), H06 (edge, DNS-01), H14
(dedicated PostgreSQL for the engine). KMS (phases 1–3) has no hosting dependency and can ship first; H32's volume
wrapping waits for it.

## 1. Data model

`kms` plugin (`p_kms`):

```sql
CREATE TABLE p_kms.keys (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, description TEXT,
  purpose TEXT NOT NULL CHECK (purpose IN ('encrypt','sign','mac')),
  algorithm TEXT NOT NULL CHECK (algorithm IN ('aes-256-gcm','ed25519','ecdsa-p256-sha256','hmac-sha256')),
  root TEXT NOT NULL CHECK (root IN ('ring','openbao','fake')), platform_owner TEXT,   -- 'vms' | 'objects' for alias/ever/*
  state TEXT NOT NULL CHECK (state IN ('enabled','disabled','deletion_scheduled','deleted')),
  primary_version INT NOT NULL, rotation_days INT, next_rotation_at TIMESTAMPTZ, imported BOOLEAN NOT NULL DEFAULT false,
  deletion_at TIMESTAMPTZ, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_kms.key_versions (key_id TEXT REFERENCES p_kms.keys(id), version INT,
  state TEXT NOT NULL CHECK (state IN ('enabled','disabled','destroy_scheduled','destroyed')),
  material_sealed TEXT,                -- ring root only; NULL once destroyed or for openbao
  public_key_pem TEXT, root_ref TEXT,  -- openbao transit key + version
  destroy_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (key_id, version));
CREATE TABLE p_kms.aliases (workspace_id TEXT, alias TEXT, key_id TEXT NOT NULL, PRIMARY KEY (workspace_id, alias));
CREATE TABLE p_kms.grants (id TEXT PRIMARY KEY, key_id TEXT NOT NULL, grantee_kind TEXT NOT NULL
  CHECK (grantee_kind IN ('account','api_key','plugin')), grantee TEXT NOT NULL, operations TEXT[] NOT NULL,
  context_constraints JSONB, expires_at TIMESTAMPTZ, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  revoked_at TIMESTAMPTZ);
CREATE TABLE p_kms.usage_hourly (key_id TEXT, version INT, principal TEXT, operation TEXT, outcome TEXT,
  hour TIMESTAMPTZ, count BIGINT NOT NULL, PRIMARY KEY (key_id, version, principal, operation, outcome, hour));
CREATE TABLE p_kms.import_params (key_id TEXT PRIMARY KEY, identity_sealed TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL);
```

`objects` plugin (`p_objects`):

```sql
CREATE TABLE p_objects.clusters (location_id TEXT PRIMARY KEY, engine TEXT NOT NULL, mode TEXT NOT NULL
  CHECK (mode IN ('cluster','single-node','external')), engine_endpoint TEXT NOT NULL, engine_secret_sealed TEXT NOT NULL,
  capabilities JSONB NOT NULL, stack_resource_id TEXT, lifecycle_gateway TEXT, generation BIGINT NOT NULL DEFAULT 1);
CREATE TABLE p_objects.buckets (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, location_id TEXT NOT NULL,
  name TEXT NOT NULL UNIQUE, engine_bucket TEXT NOT NULL UNIQUE, versioning TEXT NOT NULL DEFAULT 'off',
  public_access_block BOOLEAN NOT NULL DEFAULT true, public_prefixes TEXT[] NOT NULL DEFAULT '{}',
  lifecycle JSONB, cors JSONB, policy JSONB, lock JSONB, kms_key_id TEXT NOT NULL,
  quota_bytes BIGINT, quota_objects BIGINT, purge_at TIMESTAMPTZ, owner_service TEXT,   -- set for service-workspace buckets
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ);
CREATE TABLE p_objects.bucket_keys (bucket_id TEXT, day DATE, kms_key_id TEXT NOT NULL, kms_version INT NOT NULL,
  wrapped TEXT NOT NULL, PRIMARY KEY (bucket_id, day));               -- wrapped by KMS; destroyed with the bucket
CREATE TABLE p_objects.access_keys (id TEXT PRIMARY KEY,               -- EVER + 16 base32
  workspace_id TEXT NOT NULL, name TEXT NOT NULL, secret_sealed TEXT NOT NULL, scopes JSONB NOT NULL,
  session_scope JSONB, expires_at TIMESTAMPTZ, last_used_at TIMESTAMPTZ, revoked_at TIMESTAMPTZ,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_objects.multipart_layouts (bucket_id TEXT, object_key TEXT, version_id TEXT, part_sizes BIGINT[] NOT NULL,
  PRIMARY KEY (bucket_id, object_key, version_id));                   -- only when parts are not uniform
CREATE TABLE p_objects.usage_hourly (bucket_id TEXT, hour TIMESTAMPTZ, stored_bytes BIGINT NOT NULL,
  objects BIGINT NOT NULL, egress_bytes BIGINT NOT NULL, PRIMARY KEY (bucket_id, hour));
```

`sealed_columns`: `key_versions.material_sealed`, `import_params.identity_sealed`, `clusters.engine_secret_sealed`,
`access_keys.secret_sealed`. Ids: `kms_`, `kgr_`, `bkt_` + ULID.

## 2. Contracts

- `crates/contracts/kms`: `Kms` slot (`encrypt`, `decrypt`, `re_encrypt`, `generate_data_key`, `sign`, `verify`, `mac`,
  `ensure_platform_key(workspace, alias, owner_plugin)`; every call carries the calling principal); `KeyRoot` trait
  (`create_version`, `encrypt`, `decrypt`, `sign`, `mac`, `destroy`) with `ring` (in `kms`), `openbao`, `fake`;
  `Envelope` (`CLK1` binary layout, parse/format); event `kms.key_rotated { key_id, version }` (allow-listed).
- `crates/contracts/objects`: `ObjectEngine` (`ensure_bucket`, `put_stream`, `get_range`, `head`, `delete`, `list`,
  `list_versions`, multipart calls, `set_versioning`, `stats`, `capabilities`) used only by the gateway;
  `ObjectService` slot (`create_bucket`, `scoped_credentials`, `presign`, `usage`); `GatewayConfig` (the
  `objects.apply` payload); `Policy` types and the evaluator (pure, shared by API validation and the gateway).
- `crates/contracts/node-proto`: `objects.apply { generation, cluster, buckets[], access_keys[] (secret: Secret),
  bucket_data_keys[] (Secret), lifecycle_role }` and `objects.usage` batches from gateways.
- `crates/contracts/billing`: `Meter::ObjectGibHours`.
- `crates/server/src/config.rs`: `ONE_SEAL_KEYS_WRAPPED` + `ONE_SEAL_UNWRAP=openbao:<key>` (with `ONE_OPENBAO_ADDR` and
  a token or Kubernetes auth); unwrap through the transit `decrypt` endpoint with `crates/outbound` before the plugin
  host starts; the plain ring never enters the process environment.

## 3. The gateway (`crates/objects-gateway`, role `ever-one objects-gateway`)

- Runs as a process in the storage cluster stack (H05), configured over the agent's local socket with the latest
  `objects.apply`; `s3s` service with an `S3Auth` that looks up secrets in memory; SigV4 verification shared with
  `crates/crypto::sigv4` tests.
- Encryption: per object `file_key` (16 bytes, `ring` RNG); age payload STREAM writer/reader with seek; header stored
  as engine metadata `x-amz-meta-ever-enc` (`v1`, wrapped file key, bucket key day, nonce, plaintext size, uniform part
  size or `layout: db`); HKDF per part; plaintext MD5 and the multipart ETag computed while streaming.
- Lifecycle worker (on the assigned gateway): daily per bucket with rules, `ListObjectVersions` pages, deletes at
  ≤ 200 objects/s per bucket, skips locked versions, aborts stale multipart uploads.
- Usage: per-bucket counters (bytes and object deltas, egress) flushed every 60 s as `objects.usage`; the plugin folds
  them into `usage_hourly`; `objects.reconcile` compares with `ObjectEngine::stats` daily and records drift.

## 4. Operated engines

- `objects-seaweedfs`: the stack (3 masters, one volume server per data disk, 2+ filers on the dedicated H14
  PostgreSQL), replication setting "two copies on different nodes" (each node its own rack), a weekly scrub and a
  daily erasure-coding pass for volumes untouched 7 days (6+3, only with ≥ 9 nodes), engine access restricted to the
  gateways' addresses; single-node mode = one process with its embedded metadata store.
- `objects-rustfs`: the stack (one server per node, erasure sets over the data disks); same conformance.
- `objects-external`: endpoint + credential sealed; capabilities probed at registration.

## 5. Programs and schedules (H02)

| Program | Steps |
|---|---|
| `objects.cluster` | per location: `stack` (H05 apply of the engine stack in the service workspace) → `wait_healthy` → `probe_capabilities` → `gateways` (apply gateway processes and `objects.apply`) → `edge` (routes and wildcard certificates through H06) → `reconcile` loop |
| `objects.bucket` | `create` (engine bucket, KMS platform key, first bucket data key) → `config` (push) ; `purge` → wait 24 h (cancellable) → empty in pages → delete engine bucket → destroy bucket keys |
| `objects.bucket_keys` | daily: new bucket data key per bucket (KMS `generate_data_key`), push to gateways; keys older than the newest object using them are kept |
| `kms.rotation` | every 10 min: keys past `next_rotation_at` → new version (root `create_version`) → primary → event |
| `kms.deletion` | hourly: keys and versions past their date → root `destroy` → state `deleted`/`destroyed`; consumers notified |

## 6. Frontend

`packages/plugins/objects`: buckets list and detail (settings tabs: versioning, lifecycle, CORS, policy editor with a
"who can read" summary, lock, public access), a small-file browser (list, upload ≤ 100 MiB and download through
presigned URLs), access keys (create shows the secret once), usage. `packages/plugins/kms`: keys (purpose, versions,
rotation schedule, state, deletion countdown), aliases, grants, usage counts.

## 7. Tests

KMS: the conformance suite runs against `ring`, `fake` and `openbao` (OpenBao dev server in CI, test-only);
known-answer vectors for the envelope; planted-material scans. Objects: the three-client S3 suite (`tools/s3-suite`,
scripted, golden outputs) against the gateway on `objects-fake`, and on SeaweedFS and RustFS stacks in the node
sandbox; property tests for ranges and multipart layouts; a node-kill durability test on a three-node sandbox; the
`storage` contract conformance with `storage-s3` → gateway.

## 8. Phases

1. `crates/contracts/kms`, `kms` with the ring root, keys/versions/aliases/operations (A-H34-10, 12).
2. Rotation, deletion, grants, platform keys, audit counts, limits (A-H34-11, 13, 15 KMS part).
3. `kms-openbao`, the wrapped seal ring, BYOK import (A-H34-14, 18).
4. `crates/contracts/objects`, the gateway with `objects-fake`, buckets, access keys, policies, encryption
   (A-H34-1 fake, 2, 3, 6).
5. Versioning, lifecycle, CORS, public access, object lock (A-H34-4, 5).
6. Operated engines, `objects.cluster`, freshness, durability (A-H34-1 engines, 7, 8, 15 gateway part).
7. Metering, `ObjectService`, `storage-s3` dogfood (A-H34-9, 16).
8. Surfaces, console, docs (`docs/platform/object-storage.md`, `docs/platform/kms.md`) (A-H34-17).
