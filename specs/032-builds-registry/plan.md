# Plan H11: builds and registry

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_builds
CREATE TABLE p_builds.builds (
  id TEXT PRIMARY KEY,                                     -- bld_<ulid>
  workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', deployment_id TEXT, program_id TEXT,
  strategy TEXT NOT NULL CHECK (strategy IN ('dockerfile','detect','buildpacks','static','stack')),
  source JSONB NOT NULL,                                   -- {kind, repo, ref, commit | upload, sha256}
  fingerprint TEXT NOT NULL, reused_from TEXT, trust TEXT NOT NULL DEFAULT 'trusted' CHECK (trust IN ('trusted','untrusted')),
  executor TEXT, builder_target_id TEXT, platforms TEXT[] NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('queued','running','pushing','succeeded','failed','canceled','skipped')),
  images JSONB, plan JSONB, sbom_summary JSONB, signature_ref TEXT, error TEXT, log_tail TEXT,
  trigger TEXT, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  started_at TIMESTAMPTZ, ended_at TIMESTAMPTZ
);
CREATE INDEX builds_resource ON p_builds.builds (resource_id, created_at DESC);
CREATE INDEX builds_fingerprint ON p_builds.builds (resource_id, fingerprint) WHERE status = 'succeeded';
CREATE INDEX builds_open ON p_builds.builds (workspace_id, status) WHERE status IN ('queued','running','pushing');
CREATE TABLE p_builds.slots (target_id TEXT, slot INT, build_id TEXT, claimed_at TIMESTAMPTZ,
  PRIMARY KEY (target_id, slot));
CREATE TABLE p_builds.affinity (resource_id TEXT PRIMARY KEY, target_id TEXT NOT NULL, at TIMESTAMPTZ NOT NULL);

-- p_registry
CREATE TABLE p_registry.registries (
  id TEXT PRIMARY KEY, workspace_id TEXT,                  -- NULL = the built-in registry
  provider TEXT NOT NULL CHECK (provider IN ('builtin','oci')),
  flavour TEXT NOT NULL CHECK (flavour IN ('builtin','dockerhub','ghcr','gitlab','ecr','gar','acr','quay','harbor','generic')),
  endpoint TEXT NOT NULL, namespace TEXT, credential_sealed TEXT, ca_bundle TEXT,
  default_push BOOLEAN NOT NULL DEFAULT false, allow_delete BOOLEAN NOT NULL DEFAULT false,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE TABLE p_registry.repositories (                    -- repositories One created (retention scope)
  registry_id TEXT, name TEXT, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (registry_id, name)
);
CREATE TABLE p_registry.images (                          -- digests One pushed, for retention and signatures
  registry_id TEXT, repository TEXT, digest TEXT, build_id TEXT, pushed_at TIMESTAMPTZ NOT NULL,
  signature_ref TEXT, deleted_at TIMESTAMPTZ, PRIMARY KEY (registry_id, repository, digest)
);
CREATE TABLE p_registry.signing_keys (workspace_id TEXT, kid TEXT, public_key_pem TEXT NOT NULL,
  private_key_sealed TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), retired_at TIMESTAMPTZ,
  PRIMARY KEY (workspace_id, kid));
```

Sealed columns declared for `ever-one reseal`. The token server's RS256 key pair is an operator secret
(`ONE_REGISTRY_TOKEN_KEY`, declared in the manifest `env`); its certificate is written into zot's config.

## 2. Contracts

- `crates/contracts/build`: `BuildJob { build_id, strategy, checkout: CheckoutSpec, context, dockerfile, target,
  args, secret_refs, platforms, cache: CacheSpec { import[], export? }, outputs: [ImageTarget { registry grant,
  repository }], attest { sbom, provenance }, limits, trust }`; `BuildEvent` (log line, step, cache hit, pushed
  digest per platform, finished); `BuildExecutor`; `BuildExecutors`; `BuildPrograms` slot (`start(&mut PgConnection,
  BuildRequest) -> BuildId`, `cancel`, `outcome`); `ImageVerifier`; `fingerprint(inputs) -> String`.
- `crates/contracts/image-registry`: `Reference` (parse/normalise, Docker Hub defaults), `Digest`, `ImageRegistry`,
  `ImageRegistries`, `RegistryGrant` (`Debug` redacts), `RepoScope`, conformance scenarios (push blob/manifest,
  resolve tag, list tags with paging, HEAD semantics, delete, referrers, copy, grant expiry, scope refusal).
- `crates/contracts/node-proto`: `build.run { job, client_image, buildkit }`, `build.cancel { build_id }`,
  `build.prune { scope }`, events `build.log`, `build.step`, `build.digest`, `build.finished`.
- `crates/contracts/resources`: `schema/build.schema.json` (strategy blocks of decisions 7–12, `platforms`,
  `placement`, `registry`).

## 3. The detector (`crates/build-detect`)

`FileTree` trait (list + read with limits) with impls for a local folder, a checkout, and a remote tree (H08);
`detect(tree, overrides) -> BuildPlan`; one module per language (`node`, `python`, `go`, `rust`, `ruby`, `php`,
`jvm`, `dotnet`, `elixir`, `deno`, `static`, `procfile`) each returning a score and a partial plan; a generator per
language from embedded templates (no runtime template engine: `format!`-built, golden-tested). Base image digests in
`base-images.lock.toml`, refreshed by a monthly pull request. Fixtures in `crates/build-detect/fixtures/<n>-<name>/`
with the expected `plan.json` and `Dockerfile`.

## 4. Programs (H02)

**`builds.run`** labels: `admit` → `schedule` (`p_builds.slots` claim in a short transaction; `Wait { poll: 5 s }`
when none) → `checkout` (lease from H08; `vcs-git` path check) → `plan` → `build` (executor `start`, then `Wait`
loops consuming events; heartbeat) → `push` (digests recorded in `p_registry.images`) → `attest` (signing in the
control plane: fetch manifest digest, sign, push referrer) → `verify` (read back, verify) → `record` (status,
images, SBOM summary, affinity, usage event) → done. `on_cancel`/`on_fail`: `build.cancel`, slot release, client
container removal (idempotent by build id).

**Schedules:** `registry.gc` (daily 03:00 UTC ± 30 min jitter: compute keep set from `Releases` (H01) + last 10
builds + age, delete through `ImageRegistries`, mark `deleted_at`); `builds.cache_gc` (weekly `build.prune` per
builder); `registry.keys_rotate` (yearly per workspace, old key kept for verification). **Mirroring** is a child
program `registry.mirror` started by H01's release creation for `mirror: true` image sources.

## 5. Agent (`crates/runner-agent`, feature `node`, module `build`)

Ensures `ever-buildkitd` (rootless where `/proc/sys/user/max_user_namespaces` > 0 and the host allows; per workspace
on Ever-managed builders), runs the client container per build with the buildkitd socket mounted read-write and a
tmpfs for credentials and secrets, maps `buildctl --progress rawjson` to `build.log`/`build.step` events through H09's
redactor, applies cgroup caps in target-fallback mode, enforces timeouts. `ever-one build-step` (role inside the
client image) does clone, LFS, submodules, overlays, detection and calls `buildctl`; `ever-one static` serves `/srv`.

## 6. Frontend

`packages/plugins/builds`: build list (resource, team), build page (live log over relay frames, steps with cache
hits, images per platform, SBOM summary, signature badge, cancel), the resource Build tab (strategy, detection
preview with the generated Dockerfile, eject, platforms, placement, cache prune). `packages/plugins/registry`:
registries page (add/test/default/allow delete), repository and tag browser, signing key download.

## 7. Tests

Unit: fingerprint (one mutation per input), detector fixtures, Dockerfile `rewrite` transformer, reference parsing,
token claims. Integration (real Postgres): scheduling and slots under concurrency, reuse, retention keep-set, token
server scopes. Sandbox: `builder-node` on Docker and Podman hosts with a real buildkitd and zot; `builder-kubernetes`
on `kube-sandbox`; aarch64 builder for multi-arch; layer scan for secrets; cosign CLI interoperability (CI tool only).

## 8. Phases

1. Contracts + fakes + conformance suites; `registry` plugin with `registry-fake` (A-H11-3 fake part) — H08 phase 4
   needs this.
2. `builds` plugin + `builds.run` + `builder-node` + `dockerfile` strategy + built-in registry (zot) + token server
   (A-H11-1, 2, 4, 5, 6, 11).
3. Fingerprints, reuse, cache, cancel, logs, limits (A-H11-8, 9, 10).
4. Detector + eject + `static` (+ `ever-one static` image) + `stack` (A-H11-7).
5. Signing, SBOM, verification, retention and GC, mirroring (A-H11-12, 13).
6. `registry-oci` (ECR/GAR/ACR included), `buildpacks`, `builder-kubernetes`, multi-arch (A-H11-2, 3).
7. Metering, surfaces, console, docs (`docs/platform/builds.md`, `registry.md`) (A-H11-14, 15).
