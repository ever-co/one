# Spec 020: Image pipeline v1 — every format, an image catalogue, acceptance before selection, drift

**Parents:**
- [`provisioning-spec.md`](../ever-one-platform/specs/provisioning-spec.md) (PS) §2A.3 (`GET /v1/images`), §3.2
  (`resolve_image`), §4 (the image: formats §4.1, lock §4.2, steps §4.3, tests §4.5, rollout §4.7), §7.7 (upgrade),
  §7.9 (image drift), §10.3 (`EverInstanceImageDrift`);
- [`instance-agent-spec.md`](../ever-one-platform/specs/instance-agent-spec.md) (IA) §11.7 (the sandbox profile the OCI
  image serves);
- [spec 015](../015-agent-machines-v0/spec.md) decisions 1, 4, 9 (v0's two formats, `runtime=pending`, Packer as a
  build tool), [spec 018](../018-provisioner-v1/spec.md) decision 24 (drift deferred to here);
- constitution I (a fake beside every provider), II, VI–VIII, XII.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Every format of PS §4.1** from the one script set: the Hetzner snapshot and Proxmox template of spec 015, a signed **qcow2** (`qemu` source), the **KubeVirt containerDisk** wrapping it, and the **OCI image for gVisor `sandbox` pods** (the IA §11.7 profile) | `deploy/docker/agent-base/` |
| **The build triggers**: the monthly cron, a **runtime release** (`repository_dispatch: instance-agent-released` → a `.N` rebuild), a lock change; every artefact signed with cosign and registered in the catalogue | `.github/workflows/agent-image.yml` |
| **The image catalogue**: versions, channels, artefacts per format, acceptance results per target, promotion and retirement, `GET /v1/images` from it | `provisioner::images` |
| **Acceptance before selection**: a production or trial machine only gets an image version whose acceptance passed on its target; eval machines (the acceptance runs themselves) may use a canary that has not passed yet | `provisioner::images`, `jobs` |
| **The acceptance runner** `ever-one provision images accept`: an eval machine pinned to the version on a target, Ever One's own checks, the destroy, the result recorded; the in-machine report (`acceptance.sh`) posted with it | `crates/server/src/provision.rs` |
| **Drift**: the reconciler compares the image a machine runs with the one it was created from (`machine.image_drift {found}`), and flags machines on a version past its support window (`machine.image_drift {reason: unsupported}`) | `provisioner::reconcile` |
| **`image.gc`**: versions beyond the last three stable ones that no machine pins are retired in the catalogue | `provisioner::images` |

---

## 2. Decisions

### 2.1 Formats (PS §4.1)

1. **One script set, a profile switch.** `scripts/lib.sh` reads `EVER_IMAGE_PROFILE` (`vm`, the default, or
   `sandbox`); each script skips what the sandbox profile drops (IA §11.7): kernel and bootloader steps, the LUKS
   `/srv` units, nftables / `ufw` / `unbound`, auditd, AppArmor, the kernel sysctls, rootless Docker (so OpenClaw and
   OpenHands, which need it, are not installed: they run on `vm` only), the system `tailscaled` unit (the runtime
   starts it in userspace mode), systemd units in general. Everything else — Node, Rust, the pinned `claude-code`,
   the Agent SDK bridge, `codex`, `gh`, `kubectl`, the runtime binary, the trust anchors, `image-version` — is the
   same, from the same `versions.lock.toml`.
2. **The OCI image is built with BuildKit** (`deploy/docker/agent-base/oci/Dockerfile`, `FROM ubuntu:26.04`), not
   Packer's docker builder: the Dockerfile runs the same scripts with `EVER_IMAGE_PROFILE=sandbox`, so the steps do
   not drift, and it needs no Packer plugin. Image `ghcr.io/ever-co/agent-base:<version>`: one uid `ever-agent`
   (990), entrypoint `ever-instance-agent run --init` (the pod mode is the agent runtime v1's), nothing setuid, a read-only root
   filesystem with `/srv`, `/run/ever-instance-agent` and `/tmp` as volumes.
3. **qcow2** from Packer's `qemu` source (an Ubuntu 26.04 cloud image, KVM) running the `vm` profile; signed with
   `cosign sign-blob`, published with its SHA-256. The **containerDisk** `ghcr.io/ever-co/agent-base-vm:<version>`
   is `FROM scratch` with the qcow2 at `/disk/` (KubeVirt's layout, owned by 107). Both need a KVM runner
   (`RUNNER_KVM`), so they are gated like the Hetzner and Proxmox builds.
4. **Image tests per profile**: `tests/goss.yaml` stays the `vm` set (IT-01…IT-17); `tests/goss-sandbox.yaml` is
   the sandbox set: IT-01–IT-04 for the shipped runtimes, IT-10 (the agent cannot write the image's paths), IT-14
   (no secrets, no `enroll.toml`), IT-17, plus **no setuid/setgid file, the default user 990, no `sudo`, no SSH
   server, `runtimes.json` listing `claude-code` and `codex` only**.

### 2.2 Builds and signing (PS §4.1, §4.7)

5. **Triggers**: the monthly cron and manual dispatch (spec 015), a change to `deploy/docker/agent-base/**` (validate
   only), and a **runtime release**: the `instance-agent` release workflow sends `repository_dispatch`
   (`instance-agent-released`, with the version), which rebuilds every armed format as `YYYY.MM.N` with the new
   binary pinned. Every build lands on `canary`.
6. **Every artefact is signed** with cosign keyless (the workflow's GitHub OIDC identity): the OCI image and the
   containerDisk by digest, the qcow2 and the Packer manifests as blobs. The workflow verifies the signatures it
   just made and only then **registers** the build in the catalogue (decision 9) with each artefact's reference and
   digest. The provisioner trusts the catalogue (a staff caller wrote it over mTLS) and does not verify Sigstore
   bundles itself in v1 (§2.9 #2).
7. **Validation without credentials** grows: `validate.sh` checks the new Packer source, the profile switch in every
   script (shellcheck), both goss files, and the Dockerfiles (`docker build --check` when Docker is present).

### 2.3 The catalogue (PS §2A.3, §4.7)

8. **The catalogue is the authority on channels.** Tables `images` (family, version, channel `canary | stable |
   superseded | retired`, built and promoted when and by whom, `supported_until`, `runtime_pending`, the build's
   author), `image_artefacts` (per format: the reference — snapshot label, template name, OCI or qcow2 digest — and
   whether it is signed), `image_acceptance` (per version and target: kind `acceptance` or `eval`, passed, the
   runtime and agent of an eval, the report, the machine). The providers' channel labels stay informational: the
   provisioner resolves a channel to a version in the catalogue, then asks the backend for **that version**, so a
   promotion needs no provider write.
9. **Routes.** `GET /v1/images?channel=` for every caller (PS §2A.3: the versions a caller may pin, with
   `supported_until`). For **image administrators** (`provisioner.image_admins`, default `["ever-one-ops"]`; any other
   caller `403`): `PUT /v1/images/{version}` registers or completes a build (artefacts, `runtime_pending`, author),
   `POST /v1/images/{version}/results` records an acceptance or eval result on a target, `POST
   /v1/images/{version}:promote` and `:retire`, `GET /v1/images/{version}` (the full record).
10. **Promotion to stable** (PS §4.7) is refused with `409 {reason: promotion_blocked, missing: [...]}` unless:
    the version has been on canary for `promote_min_canary_days` (7); **acceptance passed on every platform target
    whose backend has an artefact format** of the build; at least `promote_min_evals` (20) green eval results across
    at least 3 agents, covering every runtime the profile ships; no failed acceptance and no `incident`
    result since the last pass; the image is not `runtime_pending`; and the **promoter's subject differs from the
    build's author**. A promotion moves the previous stable version to `superseded` with `supported_until` = now +
    `support_days` (90).
11. **`image.gc`** (daily, with the reconciler's timer): every version beyond the last `keep_stable` (3) stable or
    superseded ones that no non-deleted machine pins is marked `retired`. Retiring never deletes a provider
    artefact: deleting snapshots, templates and registry tags is a manual operator step (they are rebuildable
    from Git).

### 2.4 Acceptance before selection

12. **The selection gate** (`images.require_acceptance`, default `true`): when a provision job resolves an image for
    a `production` or `trial` machine, the version — the channel's version in the catalogue, or the pinned one — must
    have a passed `acceptance` result **on that machine's target**, else the job fails `image_not_found {reason:
    not_accepted}` (`422` for a request that named a version). An `eval` machine may get a `canary` version that has
    not passed yet: that is how the acceptance runs. A retired version is never selected; a superseded one only when
    pinned. With the gate off (development, the e2e configurations of earlier specs) the backends' labels decide, as
    in spec 015.
13. **The acceptance runner** `ever-one provision images accept --version V --target T [--report file.json]`
    (the `ever-one-ops` caller): creates an `eval` machine pinned to V on T, waits for `running` (and for the
    runtime's `ready` when a controller enrolls it), checks what Ever One can see (the reported image is the
    artefact's, the §1 labels, the backend's firewall/network selection), destroys it with `destroy_now
    {eval_runner}`, and records the result with the in-machine report (`acceptance.sh`) when one is given. A target's
    acceptance is never recorded as passed without the in-machine report unless the target's backend has no machine to
    report from (`--ever-one-only`, development and the doubles only: `env = dev`).
14. **The OCI image's acceptance** before the Kubernetes backend exists is local: the CI job runs the image, its sandbox goss tests
    and `ever-instance-agent --version`, and records the result for the targets of backend `k8s` as
    `kind: acceptance, scope: image` — enough to register the artefact, **not** enough for the selection gate, which
    needs a passed result on the target itself (the Kubernetes backend runs it on the agent cluster).

### 2.5 Drift (PS §7.9, §4.7)

15. **Image drift**: the machine row records the backend's image id at creation (`image_ref`); the reconciler compares
    it with the image the backend reports for the running machine (`status().image_id`) and emits
    `machine.image_drift {expected, found}` once per machine and value (a finding `image_drift`), never changing the
    machine.
16. **Unsupported images**: a machine pinned to a version whose `supported_until` has passed gets `machine.image_drift
    {reason: unsupported, version, supported_until}` once a day, so Ever Ops schedules `:upgrade-image` in the window
    (PS §4.7). Retired versions count as unsupported.

### 2.9 Settled choices

1. The OCI image is built with a Dockerfile (BuildKit) running the shared scripts, not Packer's docker builder.
2. The provisioner trusts the catalogue's signature records (the workflow verified them) instead of verifying Sigstore
   bundles itself.
3. The catalogue, not the providers' labels, decides channels; promotion writes nothing at the providers.
4. `image.gc` retires in the catalogue only; deleting provider artefacts is a manual operator step.
5. Eval results (Ever Ops' agent-release evals on canary machines) reach the catalogue through `POST …/results`
   (kind `eval`) from an image administrator; Ever Ops' own path to post them is outside this spec.
6. Promotion thresholds: 7 days, 20 green evals, 3 agents, every shipped runtime; support 90 days; keep 3 stable.

### 2.10 Not in v1 (named)

17. The KubeVirt and gVisor acceptance on the agent cluster (with the Kubernetes backend); `:upgrade-image` (spec 018 §2.6);
    deleting provider artefacts; Sigstore verification inside the provisioner; per-tenant images (PS §4.7: tenants
    never ship images).

### 2.11 Further rules

18. **A development runtime binary** (`EVER_RUNTIME_LOCAL`, or `--build-context runtime=<dir>` for the OCI build)
    installs a binary built from the checkout; the image records `runtime-state = local`, its IT-04 cosign marker is
    skipped, and like a `pending` image it is never selectable (spec 015 decision 4). This is how the OCI image is built
    and tested without a signed release.
19. **The qcow2 build VM** logs in with a one-off password the workflow generates per build (cloud-init seed on a
    `cidata` CD); `90-cleanup` locks that user as it does on Proxmox. The Packer `qemu` plugin is pinned (1.1.7,
    MPL-2.0, a build tool like the others).
20. The OCI base (`ubuntu:26.04` by index digest) and the qcow2 base (a dated Ubuntu cloud image, by SHA-256) are pinned
    in `versions.lock.toml` under `[images.*]`; `validate.sh` checks that `oci/Dockerfile` and `variables.pkr.hcl`
    repeat the same pins.
21. The VM goss set's `/etc/ever-instance-agent` listing includes the root-only `enroll/` directory (spec 016
    decision 5).
22. Registering builds in the catalogue (decision 6's last step) ships with the catalogue's routes and the
    `ever-one provision images` command it calls.
23. **Build details** (goss runs inside the OCI build): Node 25 and later ship without corepack, so `30-node` installs
    the pinned `corepack` npm package (integrity checked, `[toolchains.corepack]`) before `corepack enable`, on every
    profile; `/usr/local/bin/{rustc,cargo,…}` are small wrappers that default `RUSTUP_HOME`, not symlinks to rustup's
    proxies, because nothing that is not a login shell (goss at build time, systemd units, a pod) reads
    `/etc/profile.d`; in the sandbox profile `00-base` writes the locale and the timezone directly (no `hostnamectl`,
    `localectl`, `update-locale` in a container). The VM formats need the first two as well. The sandbox set also runs
    as the pod's uid (990) on a read-only root filesystem, so its gitleaks check skips directories that uid cannot read
    (root runs it at build time and reads them all).

---

## 3. Plugin and crate surface

- `deploy/docker/agent-base/`: `scripts/lib.sh` (profile), the scripts' sandbox skips, `qemu.pkr.hcl`,
  `oci/Dockerfile`, `containerdisk/Dockerfile`, `tests/goss-sandbox.yaml`, `validate.sh`, `README.md`;
  `.github/workflows/agent-image.yml` (`oci`, `qemu` + `containerdisk`, `register`, the dispatch trigger).
- `provisioner`: module `images` (catalogue, routes, gate, gc); migration `…_images.sql` (`images`, `image_artefacts`,
  `image_acceptance`, machine column `image_ref`); configuration `images {require_acceptance, image_admins,
  promote_min_canary_days, promote_min_evals, support_days, keep_stable}`; the reconciler's drift checks.
- `provisioner-api`: `MachineStatus.image_id` is filled by both backends (Hetzner: the server's image; Proxmox: the
  template the VM was cloned from, from its description).
- `platform-api` 1.2.0 (additive): `ImageView` gains `formats` and `accepted_targets`; the admin bodies
  (`ImageRegistration`, `ImageResult`, `ImageRecord`, `PromoteRequest`).
- `platform-client`: the admin calls; `server`: `ever-one provision images {list, show, register, result, accept,
  promote, retire}`.
- `platform-fake`: the catalogue in memory with the same gate; the conformance suite's `catalogue` case reads
  `GET /v1/images`.

## 4. Acceptance criteria

| # | Criterion | Proof |
|---|---|---|
| A2-1 | **A new image is not selectable before it passes acceptance on the target**: a production machine asking for `stable` (or pinning the new version) gets only an accepted version; an unaccepted one fails `not_accepted`; an `eval` machine gets the canary | e2e (Hetzner and Proxmox doubles) |
| A2-2 | The acceptance runner provisions the eval machine on the doubles, records a passed result with Ever One's checks and the in-machine report, and after it the version is selectable on that target and **only** there | e2e |
| A2-3 | Promotion is refused with the missing items listed (too young, a target without acceptance, too few evals, a runtime not covered, the author promoting, a failed acceptance) and allowed when they are met; the previous stable becomes `superseded` with `supported_until` | e2e + unit |
| A2-4 | Drift: a machine whose backend reports another image gets `machine.image_drift {found}` once; a machine on an unsupported version gets `{reason: unsupported}` | e2e |
| A2-5 | `image.gc` retires only versions beyond the last three stable that nothing pins | unit + e2e |
| A2-6 | The OCI sandbox image builds locally from the shared scripts, and its sandbox tests pass in a container: uid 990, nothing setuid, no SSH server, the pinned runtimes and the runtime binary answer their versions | local build + goss |
| A2-7 | `validate.sh` passes for every format (Packer, shellcheck with both profiles, both goss files, the Dockerfiles) | CI + local |
| A2-8 | `GET /v1/images` answers from the catalogue on the real service and on `platform-fake` | conformance |

## 6. Constitution check

I (the catalogue's routes are served by the real service and `platform-fake`; the backends keep their doubles),
II (Packer stays a build tool, spec 015 decision 9; cosign and goss are build tools; no new Rust dependency outside
MIT/Apache), VI (this spec), VII–VIII (each gate refusal has its known-bad control), X (nothing is deleted at a
provider), XII (no secret is baked: IT-14 in both profiles).
