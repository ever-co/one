# Spec H11: Builds and registry — from source to a signed image, on builders that are never the fleet's

**Parents:** [H01](../022-resource-model/spec.md) (releases pin digests; retention 50), [H03](../024-compute-targets/spec.md)
(capabilities), [H04](../025-node-agent/spec.md) (command channel), [H08](../029-sources/spec.md) (checkout leases,
overlays), [H09](../030-config-secrets/spec.md) (build-phase variables, redactor), [H10](../031-releases-deployments/spec.md)
(the pipeline's `build` step), [target architecture](../hosting/01-target-architecture.md) §6 and §13.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The `builds` plugin**: build program `builds.run`, builder scheduling, fingerprints and reuse, cache policy, logs, history, cancel | new backend `crates/plugins/builds` (`p_builds`); the frontend `packages/plugins/builds` grows |
| **Strategies** `dockerfile`, `detect`, `buildpacks`, `static`, `stack` (and `image` = no build) | resource spec block `build` (`crates/contracts/resources/schema/build.schema.json`) |
| **A language detector** that writes an explicit, ejectable Dockerfile | new T2 crate `crates/build-detect` (also in the CLI) |
| **BuildKit** as the engine; executors on nodes (H04 agent) and as Kubernetes pods (H07 clusters), plus a fake | contract `crates/contracts/build`; plugins `builder-node`, `builder-kubernetes`, `builder-fake`; agent module `build` |
| **The `image-registry` contract**: built-in OCI registry and external registries, credentials, retention, garbage collection, mirroring | contract `crates/contracts/image-registry`; plugin `registry`; providers `registry-zot` (built-in), `registry-oci` (external), `registry-fake` |
| **Supply chain**: signatures (cosign-compatible, per-workspace key), SBOM and provenance attestations | `registry` plugin + BuildKit attestations |
| **A static file server image** for static builds | `ever-one static` (role of the existing binary), image `ever-one-static` |

## 2. User scenarios

1. **A Dockerfile on a BYO builder (P1).** `web` builds from `./Dockerfile` (target `runtime`) on the workspace's node
   labelled builder; the image lands in the built-in registry as `<ws>/<project>/web@sha256:…`, signed, with an SBOM,
   and the release pins it. *Test:* `node-sandbox` builder + `registry-zot` container; `cosign verify --key` accepts
   the signature (interoperability, CI-only tool).
2. **Detect a Next.js app (P1).** No Dockerfile; the detector finds pnpm, Node 22 (`.nvmrc`), Next.js standalone
   output, port 3000; writes a multi-stage Dockerfile shown in the console; "Eject" commits it to a branch and switches
   the resource to `dockerfile`. *Test:* golden fixtures (byte-identical Dockerfiles) for ≥ 80 sample repositories.
3. **A static SPA (P1).** `vite build` → `dist/`, SPA fallback on, served by `ever-one static` behind the edge.
   *Test:* deep link `/settings/profile` answers `index.html`; `/assets/x.js` has a one-year immutable cache header.
4. **A build secret stays secret (P1).** `NPM_TOKEN` is a build secret; neither the image layers nor the history nor
   the build log contain it. *Test:* layer scan with a leaking Dockerfile as control; log redaction (H09).
5. **Cancel (P1).** A user cancels a 20-minute build; only that build stops, its slot frees within 10 s, other builds
   on the same builder continue. *Test:* two concurrent builds; cancel one.
6. **A stack with two images (P2).** A Compose file with `web` (build `./web`) and `worker` (build `./worker`), plus
   Valkey (image): two builds run in parallel, Valkey is pulled. *Test:* fixture stack.
7. **Buildpacks (P2).** A Java Spring Boot repository built with a Paketo builder image; SBOM from the buildpacks.
8. **An external registry (P2).** Images go to a workspace's Amazon ECR; push tokens are minted per build from a
   sealed access key; nodes pull with a short-lived token. *Test:* `registry-fake` with the ECR token dance; live tier.
9. **Two architectures (P2).** A resource placed on `arm64` and `x86_64` nodes builds a two-platform index natively on
   one builder of each architecture. *Test:* sandbox with an aarch64 builder.

## 3. Decisions

### 3.1 Ownership and where builds run

1. **Plugins:** `builds` (build program, scheduling, history), `registry` (registries, credentials, token server,
   signing keys, retention), providers behind two new contracts (decisions 6, 27). No plugin depends on another;
   `deployments` starts builds through the `BuildPrograms` slot in `crates/contracts/build`.
2. **Builds never run on the One API process, never on the fleet cluster, never on the fleet's CI builder pool**
   (architecture §13). Placement, in order: (a) the workspace's **builder nodes** (any node or pool with the `build`
   capability and label `ever.role=builder`); (b) a builder **Kubernetes cluster** the workspace attached (H07) and
   marked for builds; (c) **Ever-managed builders**: a platform `node-pool` of dedicated rented servers in the customer
   capacity, never serving workloads; (d) if the workspace allows it (`builds.placement: target-fallback`, default on
   for BYO-only workspaces), the **target node itself**, with BuildKit capped at 50 % CPU and 50 % memory (min 1 GiB)
   and `nice 10`, and a warning on the resource. Workspace setting `builds.placement: own | ever | target-fallback`
   picks among them.
3. **The `build` capability** is an additive key in H03's closed capability set: `build { engine: buildkit,
   arch[], slots, rootless, cache_gib }`, computed by the agent's facts.
4. **Scheduling:** among builders of the needed architecture with a free slot, prefer the one that last built the
   resource (warm cache), then the least loaded; ties broken randomly. A builder's `slots` default to
   `max(1, cpus/2)` (≤ 8) on BYO nodes and 1 per 4 vCPU on Ever-managed builders.

### 3.2 Engine and executors

5. **BuildKit** (Apache-2.0) is the engine everywhere. On a node, the agent runs one labelled `ever-buildkitd`
   container (official image pinned by digest; state on a labelled volume; rootless when the host supports user
   namespaces, required on Ever-managed builders) and, per build, a short-lived `ever-build-<id>` client container
   (`ever-one-builder` image: `git`, `git-lfs`, `buildctl`, the `ever-one` binary for detection) that clones, applies
   overlays and drives `buildctl` over buildkitd's unix socket. **No build ever sees the container engine's socket.**
   On Ever-managed builders each workspace gets its own buildkitd instance (separate state and cache), removed after
   24 h idle.
6. **Executor contract** `crates/contracts/build`: `BuildExecutor { kind, start(BuildJob, key) → handle,
   events(handle) → stream (log lines, steps, digests), cancel(handle), prune_cache(scope) }`, registry
   `BuildExecutors`. Providers: `builder-node` (sends `build.run`, `build.cancel`, `build.prune` over H04's link: an
   additive `node-proto` command group), `builder-kubernetes` (one pod per build in namespace `ever-builds` of an
   attached cluster: rootless BuildKit in daemonless mode, `seccompProfile: Unconfined` and user namespaces where the
   cluster supports them, an init container for the checkout, remote cache only), `builder-fake`.

### 3.3 Strategies

7. **`dockerfile`**: `dockerfile_path` (default `Dockerfile` under `root_dir`), `context` (default `root_dir`),
   `target`, `build_args` (H09 build-phase plain values), `secrets_mode: mount (default) | rewrite`, `platforms`,
   `ssh: false` (no SSH agent forwarding), extra hosts refused. `.dockerignore` honoured. `rewrite` adds
   `--mount=type=secret,id=<NAME>,env=<NAME>` to every `RUN` so existing Dockerfiles use secrets without editing.
8. **`detect`**: `crates/build-detect` reads a file tree (a local folder, a checkout, or H08's `list_tree`/`read_blob`
   for the console's scan) and returns `BuildPlan { language, framework, versions, install, build, start, port,
   static_output?, system_packages[], warnings[], dockerfile }`. Covered in v1, each with fixtures: Node.js (npm,
   pnpm, yarn, bun; Next.js standalone, Nuxt/Nitro, Remix, SvelteKit, Astro, Vite SPA, NestJS, Express), Deno, Bun,
   Python (pip, Poetry, uv, Pipenv; Django, FastAPI, Flask), Go, Rust, Ruby (Bundler; Rails), PHP (Composer; Laravel,
   Symfony), Java and Kotlin (Maven, Gradle; Spring Boot, Quarkus), .NET, Elixir (Phoenix releases), plain HTML, a
   `Procfile` start command for any of them. A repository with a `Dockerfile` suggests `dockerfile`, with a Compose
   file `stack`, with `ever.yml` a Zero site (H21). Versions come from `.tool-versions`, `mise.toml`, `.nvmrc`,
   `.node-version`, `engines`, `.python-version`, `pyproject.toml`, `go.mod`, `rust-toolchain.toml`,
   `.ruby-version`, `composer.json`, `global.json`. Overrides in the `build` block (`install`, `build`, `start`,
   `base_image`, `system_packages`, `port`). Output is deterministic (same tree → byte-identical Dockerfile; a
   `detector_version` joins the fingerprint), uses official base images pinned by digest at detector release, runs
   as a non-root user, and uses BuildKit cache mounts for package managers.
9. **Eject**: `builds.eject` writes the generated Dockerfile (+ `.dockerignore`) to a new branch `ever/eject-<short>`
   through H08's provider as the person (`write_file`, exists) and returns the compare URL, or downloads it; the
   resource switches to `dockerfile` when the user merges.
10. **`buildpacks`**: the Cloud Native Buildpacks lifecycle (`creator`, Apache-2.0) runs inside the chosen builder
    image (default `paketobuildpacks/builder-jammy-base`, any CNB builder selectable, pinned by digest), publishing
    straight to the registry with the registry cache image; no container engine needed.
11. **`static`**: a build command and an output directory (`dist`, `build`, `out`, `public` detected); the output is
    copied into `FROM ghcr.io/ever-co/ever-one-static` → `/srv`. `ever-one static` (a new role of the existing
    binary, beside `site`) serves files with SPA fallback (`spa: true`), a custom 404 page, `Cache-Control` rules
    (hashed assets one year immutable, HTML `no-cache`), precompressed `.br`/`.gz`, header rules, and redirects read
    from an optional `ever-redirects.txt` (`from to status` per line). A static resource is a normal workload, so rollback and promote need nothing special;
    serving straight from the edge is a later optimisation.
12. **`stack`**: every Compose service or App manifest image role with a build context is built as its own build
    (in parallel, deduplicated by fingerprint), images without one are pulled (H05). Inline sources (H08 decision 28)
    use the same strategies.
13. **Zero renders keep their path** (`0 build` as a `tasks` run) until H21 moves Zero sites onto compute.

### 3.4 Inputs

14. **Checkout** comes from H08 (`SourceCheckout`: URL, commit, depth, submodules, LFS, a credential lease ≤ 60 min
    delivered to the client container's tmpfs). An upload uses a scoped read lease valid for 15 minutes. Its
    normalized SHA-256 defines content identity. The durable run stores metadata only. The executor fetches and
    verifies the archive over HTTPS or loopback, without redirects. Stack builds still require Git. Git
    overlays apply before the build. For `vcs-git` sources the build first compares the new commit with the last built
    one on a blobless fetch and ends `skipped` when no watched path changed (H08 decision 21).
15. **Build arguments and secrets** come from H09 (phase `build`/`both`): plain values → `--build-arg`; secrets →
    `--secret id=<NAME>` from tmpfs files, never arguments, environment of the client, or files in the context.
    Reserved names refused as build arguments: `DOCKER_*`, `BUILDKIT_*`, `HTTP_PROXY`-family only when set by the
    platform. Pass `EVER_ONE_BUILD` and any applicable `EVER_ONE_GIT_SHA` and `EVER_ONE_GIT_REF`. Uploads
    have no synthetic Git revision. Unused arguments do not affect the cache. Before `push`, the builder scans the image config (environment,
    labels, history, entrypoint) and every layer's text files under 1 MiB for the build's secret values; a hit fails
    the build with the variable's name (never the value).
16. **Custom CA bundles** a workspace uploads for its private registries and Git hosts are mounted into buildkitd and
    the client (read-only), never into the image.

### 3.5 Cache, fingerprints, reuse

17. **Cache:** buildkitd's local cache per builder (GC: keep 20 GiB or 15 % of the disk, whichever is smaller, and
    entries younger than 14 days), plus a registry cache `…/<resource>/cache:<ref-label>` (`mode=max`) imported from
    the resource's own ref and its default branch. Untrusted builds (fork pull requests, H12) import the default
    branch's cache read-only and never export.
18. **Fingerprint** = SHA-256 over: commit (or upload SHA-256, or inline document hash), `root_dir`, strategy and its
    options, build-argument values, a keyed HMAC of build-secret values, overlay hashes, platforms, detector or
    builder-image digest. A succeeded build with the same fingerprint whose images are retained is **reused** (no
    builder runs; the deployment says "reused bld_…"). `force_rebuild` skips reuse; `no_cache` also skips the caches.

### 3.6 Running builds

19. **The program `builds.run`** (H02; group `build:<resource>:<ref>` `Supersede` when H10 cancels, else `Queue`):
    `admit` (billing gate `TaskStart` on Ever-managed builders; workspace concurrency) → `schedule` (decision 4; waits
    for a slot) → `checkout` → `plan` (detection, stack expansion) → `build` (executor; heartbeats every 15 s) →
    `push` → `attest` (decision 31) → `verify` (signature read back from the registry) → `record` → done; `on_cancel`
    and `on_fail` release the slot and remove the client container.
20. **Limits:** timeout 30 min by default, up to 120 min (H24 plans may lower); per build on Ever-managed builders 4
    vCPU, 8 GiB, 50 GiB scratch; workspace concurrency 4 builds by default (H24 sets per plan), 50 queued
    (`429` beyond); one active build per resource and ref (H10's queue decides which).
21. **Cancel** stops exactly one build: the program's `cancel` semaphore → `build.cancel` → `buildctl` session
    cancelled and the client container stopped (SIGTERM, 10 s, SIGKILL); the slot is free within 10 s.
22. **Logs** stream live as relay log frames (spec 012 R60) to the console and are persisted as `build` records in the
    `logs` plugin with `attributes.build_id`, after H09's redactor ran on the builder. Per build ≤ 50,000 lines or 20
    MiB persisted (head 5,000 + tail 45,000 kept, a marker between); a "debug" switch adds BuildKit's plain progress. A
    failure stores the last 200 lines on the build row for notifications (H17).
23. **Multi-architecture:** `platforms` default to the architectures of the resource's placement (H03 capabilities);
    each platform builds natively on a builder of that architecture when one exists, otherwise with emulation on a
    builder that allows it (warning: slower); the result is one OCI index.
24. **History:** `p_builds.builds (id bld_…, workspace_id, project_id, environment_id, resource_id, ref_key,
    deployment_id, strategy, source jsonb, fingerprint, reused_from, executor, builder_target_id, platforms, status
    queued|running|pushing|succeeded|failed|canceled|skipped, images jsonb, sbom_summary jsonb, signature_ref,
    error, log_tail, started_at, ended_at, created_by, trigger)`, kept 365 days.

### 3.7 The registry contract

25. **`ImageRegistry`** (`crates/contracts/image-registry`, named so it does not collide with the existing
    `crates/registry`): `capabilities() → { delete, referrers, token_auth, webhooks, tag_listing, scoped_grants }`
    (`scoped_grants`: each grant's credential opens only its scopes; untrusted builds push only where it holds);
    `resolve(cred, reference) → { digest, media_type, platforms }`; `tags(cred, repository, page)`; `push_grant(scope,
    ttl)` and `pull_grant(scope, ttl) → RegistryGrant { username, password | token, expires_at }`; `delete(cred,
    repository, digest)`; `referrers(cred, repository, digest)`; `copy(src, dst)`. A conformance suite runs against
    `registry-fake`, `registry-zot` (container in CI) and `registry-oci` (against a CNCF Distribution container,
    Apache-2.0, as the generic stand-in). Rust client: `oci-client` (Apache-2.0).
26. **Registries** `p_registry.registries (id reg_…, workspace_id (NULL = the built-in one), provider builtin|oci,
    flavour dockerhub|ghcr|gitlab|ecr|gar|acr|quay|harbor|generic, endpoint, namespace, credential_sealed, ca_bundle,
    default_push, allow_delete, created_by)`. A workspace has one default push registry (the built-in one when
    available, decision 27); any number of pull registries.
27. **The built-in registry** is `registry-zot`: One configures and operates zot (Apache-2.0; OCI 1.1 with
    referrers, deduplication, garbage collection, S3 storage). Authentication is One's **token server**
    (`GET /v1/registry/token`, the distribution token protocol): it issues RS256 tokens (existing `crates/crypto` JWT)
    valid 5 minutes, scoped to `repository:<ws-slug>/<project-slug>/<resource>:pull|push`, to builders and agents
    (grants), and to people with `registry:push` through a personal API key used as the password (`docker login`).
    Repositories are namespaced per workspace and resource; a resource can never push into another resource's
    repository, and no image name is shared between resources. Hosted: storage on S3-compatible storage in the
    customer capacity, host `one-registry.ever.app` (Q-H11-2); self-host: optional service in the compose bundle (H35),
    host `ONE_REGISTRY_HOST`.
28. **External registries** (`registry-oci`): username + password/token for generic, Docker Hub, GHCR, GitLab, Quay,
    Harbor; ECR (an access key sealed, `GetAuthorizationToken` per grant, AWS SDK for Rust), Google Artifact Registry
    and Azure Container Registry (service-account / service-principal tokens per grant). Credentials are sealed,
    delivered just in time (H05 decision 19), never written to an engine's config file.
29. **No registry** (`builds.registry: local`, single BYO node only): the build runs on the target node and the image
    stays in its engine, labelled `ever.managed`; rollback is limited to images H05's prune keeps (current and two
    previous). Refused for pools, Kubernetes and platform targets.
30. **Tags and retention:** images are pushed by digest with tags `sha-<12>`, `bld-<id>`, and `ref-<label>` (mutable),
    never `latest`. Kept: every digest referenced by a release that H01 keeps (last 50 per resource and every pointed
    one), the last 10 successful builds per resource, and anything younger than 7 days; `registry.gc` (daily) deletes
    the rest from the built-in registry (zot GC after 1 h) and from external registries only where `allow_delete` is
    on and only for repositories One created. Mirroring: `mirror: true` on an image source copies the resolved digest
    into the built-in registry at release time (upstream deletions and rate limits stop mattering).

### 3.8 Supply chain

31. **Signatures:** every pushed digest is signed with the workspace's ECDSA P-256 key (`p_registry.signing_keys
    (workspace_id, kid, public_key_pem, private_key_sealed, created_at, retired_at)`, sealed with `Sealer`, signing in
    the control plane with `p256`/`ecdsa`, MIT/Apache-2.0) in the cosign-compatible simple-signing format, stored as
    an OCI referrer (or the `sha256-<digest>.sig` tag where referrers are missing). The public key is published at
    `GET /v1/registry/keys/{workspace}`. Spec 020's rule applies: the build is recorded only after the signature is
    read back and verified.
32. **SBOM and provenance:** BuildKit attestations `--attest type=sbom` (SPDX JSON) and `type=provenance,mode=max`
    (SLSA), stored in the image index; buildpacks builds keep the lifecycle's SBOM. `sbom_summary` (package count,
    licence counts) is indexed on the build row for H30's scanning.
33. **Verification** `ImageVerifier::verify(digest, policy) → Verified { kid } | Refused` is offered to H10's
    `artefacts` step (environment setting `require_signed: true`, default on for `production`) and to H30. Where the
    environment requires signatures, the node agent also verifies the digest against the workspace's public key (sent
    with `apply`) before it pulls (H05 decision 19), so an image swapped in a registry is refused on the node.
    **What counts as signed** (so the production default does not refuse third-party images): an image signed by the
    workspace key (decision 31), by an identity in H30's `trusted_signers` (H30 decision 24), or a digest pinned in a
    verified H22 catalogue bundle (H22 decision 11). Anything else is refused by name, with the three ways to pass
    (Q-H11-7).

### 3.9 Billing and surfaces

34. **Metering:** builds on Ever-managed builders record machine time with the existing meter `RunnerSeconds` (id
    `build:<bld>`, source `builds`, detail `builder:<size>`), gated by `GatedWork::TaskStart`; builds on the workspace's
    own nodes or clusters add nothing (their node time is metered, spec 001 D18). `BuilderSeconds` (active people) is
    untouched.
35. **Surfaces:** actions `builds.start|cancel|list|get|logs|detect|eject|cache_prune`, `registry.list|create|update|
    delete|test|tags|token|keys`. REST `/v1/builds…`, `POST /v1/builds/detect`, `/v1/registry/registries…`,
    `GET /v1/registry/token`, `GET /v1/registry/keys/{workspace}`. CLI `ever-one build <resource> [--no-cache]`,
    `ever-one builds list|logs|cancel`, `ever-one build detect [path]` (local, offline), `ever-one build eject`,
    `ever-one registry add|list|login|tags`. MCP tools. Permissions `builds:read|create|manage`,
    `registry:read|push|manage`. Topic `builds:<workspace>` (`build.queued|started|succeeded|failed|canceled|skipped`;
    fields `id, resource_id, status, strategy, duration_ms, reused`).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/build` | T1 | `BuildExecutor`, `BuildExecutors`, `BuildJob`, `BuildPrograms` slot, `ImageVerifier`, fingerprint |
| `crates/contracts/image-registry` | T1 | `ImageRegistry`, `ImageRegistries`, `RegistryGrant`, conformance suite |
| `crates/build-detect` | T2 | detector, Dockerfile generator, fixtures |
| `crates/plugins/builds` | T4 | `p_builds`, `builds.run`, scheduling, reuse, logs, actions |
| `crates/plugins/registry` | T4 | `p_registry`, token server, signing keys, retention, mirroring |
| `crates/plugins/registry-zot`, `registry-oci`, `registry-fake` | T4 | providers |
| `crates/plugins/builder-node`, `builder-kubernetes`, `builder-fake` | T4 | executors |
| `crates/contracts/node-proto` + `crates/runner-agent` | T1 / — | `build.*` commands; agent `build` module; `ever-one static` role |
| `deploy/docker/{builder,static}` | — | `ever-one-builder` and `ever-one-static` images (built by the One image pipeline) |
| `packages/plugins/builds`, `packages/plugins/registry` | — | build list and page with live log; build settings form with detection preview and eject; registries page |

## 5. Surfaces

See decision 35. The resource's Build tab: strategy picker with the detection result and generated Dockerfile,
builder placement, cache controls, last builds; the build page: live log, steps, images per platform, SBOM summary,
signature status.

## 6. Acceptance criteria

- **A-H11-1** Existing `tasks`, Zero build and Builds-page tests pass unchanged.
- **A-H11-2** The executor conformance suite passes on `builder-fake`, `builder-node` (sandbox, Docker and Podman
  hosts) and `builder-kubernetes` (`kube-sandbox`).
- **A-H11-3** The registry conformance suite passes on `registry-fake`, `registry-zot` and `registry-oci` (Distribution
  container); ECR/GAR/ACR token flows pass against fakes and the live tier.
- **A-H11-4** No build runs on a target outside decision 2's order (scheduler property test); a workspace without
  builders and with `target-fallback` off gets a clear "no builder" error (control: one builder added).
- **A-H11-5** No build container mounts the engine socket (sandbox inspection of every build container).
- **A-H11-6** Build secrets appear in no layer, history entry or persisted log line (leaking-Dockerfile control).
- **A-H11-7** Detector golden fixtures (≥ 80 repositories) produce byte-identical Dockerfiles; each builds and its
  container answers on the detected port in the sandbox.
- **A-H11-8** Fingerprint reuse: an identical second request starts no builder; changing any fingerprint input (one
  mutation per input) builds again.
- **A-H11-9** Cancel stops only the targeted build and frees its slot within 10 s.
- **A-H11-10** Fork-mode builds never export cache (registry write log is empty for the cache ref).
- **A-H11-11** Token server: tokens are scoped to one workspace's repositories, expire after 5 minutes, and a push to
  another resource's repository is refused (control: own repository).
- **A-H11-12** Retention keeps every digest of a retained release and deletes an unreferenced 8-day-old digest; external
  registries are never pruned without `allow_delete` (fake delete log empty).
- **A-H11-13** Every recorded build has a signature that verifies with the published key and an SBOM; a tampered
  manifest fails verification.
- **A-H11-14** `RunnerSeconds` events are recorded once per build on Ever-managed builders and never for BYO builders.
- **A-H11-15** Every action is reachable from REST, CLI and MCP.
- **A-H11-16** A `dockerfile` build honours `dockerfile_path`, `context`, `target` and `.dockerignore` (an ignored
  file is absent from the image; a non-ignored one as control), receives build arguments, and refuses SSH forwarding
  and extra hosts.
- **A-H11-17** Every built image is pushed and recorded by digest; the release and every target apply name the digest,
  never a tag, and no `latest` tag is ever written (registry write log).
- **A-H11-18** A `static` build serves its output through `ever-one static` with SPA fallback, the custom 404,
  immutable caching for hashed assets and `no-cache` for HTML, and the redirects file.
- **A-H11-19** A `stack` with three build contexts, two of them identical, starts two builds in parallel and pulls the
  image-only services; every service's release entry carries its digest.
- **A-H11-20** Limits hold: the 5th concurrent build of a workspace waits, the 51st queued answers 429, a build past
  its timeout ends `error` (timeout) and frees its slot.
- **A-H11-21** Build logs arrive live on the console and are persisted redacted and truncated per decision 22 (a
  planted secret value in the output is hidden; 60,000 lines keep head, tail and the marker); a failed build row holds
  its last 200 lines.

## 8. Not in this spec

Image vulnerability scanning and admission policy (H30); CI pipelines and test steps (H33); Zero builds (H21);
per-plan build quotas and prices (H24); serving static files directly from the edge (later); Windows containers
(not supported).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H11-1 | Where customer builds run on Ever's infrastructure | Dedicated rented builder servers in the customer capacity; never the fleet cluster, never the fleet's CI builder pool. |
| Q-H11-2 | Hosted registry host | `one-registry.ever.app` (not `*.ever.co`: it serves user content; on `ever.app`, One's labels start with `one-`). |
| Q-H11-3 | Isolation between workspaces on shared Ever-managed builders | Rootless buildkitd per workspace, separate caches, no shared state; a VM per build where H31 is available. |
| Q-H11-4 | Build billing | Builds on Ever-managed builders are machine time on `RunnerSeconds`; builder (people) time of spec 013 is a separate meter. |
| Q-H11-5 | Target-node fallback when no builder exists | On for BYO-only workspaces, capped and warned; off on platform targets. |
| Q-H11-6 | Default buildpacks builder image | `paketobuildpacks/builder-jammy-base`, pinned by digest. |
| Q-H11-7 | Signatures in production by default | Required: `require_signed` is on for `production`, off elsewhere; H30 trusted signers and H22 signed-bundle digests count as signed (decision 33). |
| Q-H11-8 | How static sites are served | By the `ever-one static` process (one path for nodes and Kubernetes, the same rollback); serving from the edge is an optimisation behind the same `static` strategy (H39). |

## 10. Constitution check

I (plugins behind two new contracts, each with a fake and two real providers) ✓ · II (BuildKit, zot, CNB lifecycle,
Distribution are operated Apache-2.0 software; `oci-client`, `p256`, `ecdsa`, AWS SDK: Apache-2.0/MIT; `git` runs as
an operated binary in the builder image, as in the runner image) ✓ · III (images are OCI, exportable, signed with keys
the workspace can download; generated Dockerfiles are ejectable) ✓ · IV (build status and logs live) ✓ · V (build list
paginated; detection < 2 s for 20,000 files) ✓ · VI ✓ · VII (conformance suites, sandboxes, controls) ✓ · VIII (the
built-in registry is optional for self-hosts; external registries or local mode work without it) ✓ · IX ✓ · XII ✓ · XIII
(D-H0) ✓.
