# Spec H33: CI runners — ephemeral GitHub Actions and GitLab CI runners on Ever capacity, billed by the minute

**Parents:** [H31](../052-virtual-machines/spec.md) (VMs, pools, service workspace, `Machines`, custom images),
[H32](../053-networks-storage/spec.md) (IPv4 egress NAT, firewalls), [H34](../055-object-storage-kms/spec.md) (cache
buckets, scoped credentials), [H03](../024-compute-targets/spec.md)/[H05](../026-node-runtime/spec.md) (the container
substrate on a workspace's own nodes), [architecture](../hosting/01-target-architecture.md) §13.

---

## 1. What this adds

Teams run their CI on GitHub or GitLab and want fast, isolated machines paid by the minute. H33 serves those jobs from
Ever capacity. Billing follows spec 001 D18 (bill by time wherever a charge can logically be time-based, and charge
nothing else): runner time is time; nothing else is charged.

| Piece | Where |
|---|---|
| **Orchestration**: classes, the job queue, concurrency, pools demand, job lifecycle, reconcile | new plugin `ci` (`p_ci`) |
| **The seam**: `CiProvider` (GitHub, GitLab, fake) and `RunnerSubstrate` (vm, container, fake) | `crates/contracts/ci` (T1) |
| **GitHub Actions**: a dedicated GitHub App, `workflow_job` webhooks, just-in-time runner configs | plugin `ci-github`; `crates/github-app` (T2, factored out of `vcs-github`) |
| **GitLab CI**: job webhooks, one runner registration per job | plugin `ci-gitlab` |
| **Runner images** | spec 020 pipeline, families `ci-ubuntu-24.04`, `ci-ubuntu-26.04` |
| **Runtime API and boot client** for runner machines (assignment, cache) | `ci` routes `/v1/ci/runtime/*`; One binary role `ever-one ci-boot` |
| **Caches**: the Actions cache service for the stock cache action; GitLab's S3 cache | `ci` + H34 buckets |
| **Billing per minute** | meter `CiRunnerVcpuMinutes` |

## 2. User scenarios

1. **A GitHub org on Ever runners (P1).** An admin installs the "Ever One Runners" GitHub App on org `acme` and links
   it to the workspace; a job with `runs-on: ever-4` starts on a fresh VM within 30 s (warm pool), and the usage page
   shows its minutes. *Test:* `ci-fake` (webhooks + JIT API) end to end; the live tier on a `ever-co` test repository.
2. **A burst (P1).** 60 `ever-4` jobs arrive with a 64-vCPU limit: 16 run, 44 wait in order and start as others end;
   nothing waiting is billed. *Test:* fake clock.
3. **Cache (P1).** The stock cache action saves and restores between runs unchanged; a pull-request branch reads the
   default branch's cache and writes its own. *Test:* live tier; scope rules on the fake.
4. **GitLab (P1).** A project job with `tags: [ever-2]` and `image: node:24` runs in Docker on a fresh VM; the runner
   registration is deleted afterwards. *Test:* `ci-fake` GitLab mode; live tier on gitlab.com.
5. **Own capacity (P2).** A workspace defines class `self-4` with substrate `container` on its own node; jobs run as
   containers there and no CI minutes are billed. *Test:* `node-sandbox`.
6. **A lost webhook (P2).** A `workflow_job` delivery fails; within 5 minutes the reconciler finds it in the App's
   delivery log and the job runs. *Test:* fake delivery log.
7. **Debug a failed job (P2).** A class with `hold_on_failure: 30` keeps the VM after a failure; `ever-one ci console
   <job>` opens its serial console. *Test:* sandbox.
8. **A fork pull request on a public repository (P2).** Refused by default; runs after the repository opts in.

## 3. Decisions

### 3.1 Ownership and substrate

1. **A new plugin `ci`** (schema `p_ci`, routes `/v1/ci/…`) owns classes, jobs, runner machines, concurrency, pool
   demand, the runtime and cache APIs and CI billing. Providers and substrates register into `crates/contracts/ci`.
   It is separate from One's `runner` contract (consoles, tasks) and from H11 (building apps One deploys).
2. **Default substrate: one fresh VM per job** — an H31 VM taken from a pool in the platform service workspace (H27
   decision 5), with H32's IPv4 egress NAT, destroyed after the job. CI runs untrusted code that expects root, Docker and kernel features;
   a VM is the isolation boundary. **Second substrate: `container`** on a workspace's own `node` targets (H05), opt-in
   per class, never offered on platform targets. A fake substrate serves tests.
3. **Placement:** customer jobs never run on the fleet's CI builder pool or on the fleet cluster; platform runner
   capacity is H31 hosts in a runner location. Ever's own repositories keep building on the fleet's CI builder pool
   (Q-H33-8).

### 3.2 Providers

4. **GitHub: a dedicated App "Ever One Runners"**, separate from the deploy App, so a team that only
   deploys never grants runner permissions. Permissions: `actions: read`, `metadata: read`,
   `organization_self_hosted_runners: write` (organisations), `administration: write` (requested only for personal
   accounts, which have repository-level runners only). Events `workflow_job`, `installation`,
   `installation_repositories`. Env `ONE_CI_GITHUB_APP_ID`, `ONE_CI_GITHUB_APP_PRIVATE_KEY`,
   `ONE_CI_GITHUB_WEBHOOK_SECRET`; webhook `/v1/hooks/ci-github` (root router, the platform's webhook exception) with
   HMAC verification and delivery de-duplication (the `vcs-github` pattern). The App JWT and installation-token code
   moves from `vcs-github/src/api.rs` into the T2 crate `crates/github-app`, used by both plugins (no behaviour change
   for `vcs-github`).
5. **Linking:** an admin links an installation to one workspace through the install callback with a signed state;
   repositories: all or a selected list; organisations use org-level runners in the runner group `Default` unless the
   workspace names another.
6. **GitLab:** per project or group the workspace provides an access token with scopes `create_runner` and
   `manage_runner` (sealed; gitlab.com or a self-managed URL); One creates the "Job events" webhook with a secret token
   (`X-Gitlab-Token`) at `/v1/hooks/ci-gitlab/{binding}`.

### 3.3 Labels and classes

7. **Built-in classes** on platform capacity: `ever-2`, `ever-4`, `ever-8`, `ever-16`, `ever-32` (H31 `standard`
   family: that many vCPUs, 4 GiB each; disk 75 GiB up to 4 vCPU, 150 GiB above), `-arm` for aarch64, image suffix
   `-ubuntu-24.04` (default) or `-ubuntu-26.04`. A job is ours when its labels (GitHub `runs-on`; GitLab `tags`) hold
   exactly one class label plus only `self-hosted`, `linux`, `x64`/`arm64` or the image suffix; others are ignored.
8. **Custom classes** per workspace: label (prefix `ever-` reserved), substrate, size, image (a catalogue family or a
   workspace custom image, H31 decision 40), location, `max_concurrent`, `hold_on_failure` (0–60 min), `docker`
   (`on` on VMs; `off` or `rootless` on containers), `max_job_hours` (1–24, default 6).

### 3.4 The job flow

9. **States:** `queued` → `waiting` (limits or capacity) → `provisioning` → `assigned` → `running` → `completed` |
   `failed` | `canceled` | `expired`. Program `ci.job` per job: `accept` (class match, repository enabled, fork policy,
   gate) → `admit` (decision 13) → `machine` (take a pooled VM, else create one) → `credential` (GitHub: a JIT runner
   config named `ever-<job id>` with the class labels; GitLab: a runner registered with the class tags, locked to the
   project, `run_untagged: false`, one job) → `assign` → `wait` (webhooks `in_progress`/`completed`; GitLab
   `running`/`success|failed|canceled`) → `teardown` (the guest powers off when the runner exits; `Machines.destroy`;
   the GitLab runner deleted) → `bill`.
10. **Assignment is pulled, not pushed:** the machine boots with `ever-one ci-boot` and a runtime token (RS256 JWT,
    audience `ci-runtime`, bound to the machine, ≤ 24 h) in cloud-init; it long-polls `GET /v1/ci/runtime/assignment`
    and receives the JIT config or GitLab token exactly once, then starts the runner (`run.sh --jitconfig`;
    `gitlab-runner run-single --max-builds 1` with the Docker executor). One never connects into the machine.
11. **Runner credentials are one-time:** held sealed only until delivered, then deleted; never logged.
12. **Jobs and runners are not one-to-one:** a JIT runner may take another queued job with the same labels in its
    scope, so `ci` never runs more runners than matching queued jobs per (scope, class), and destroys an assigned
    runner that has not started a job within 10 minutes.

### 3.5 Concurrency, capacity, timeouts, reconcile

13. **Limits:** per workspace `ci.concurrent_vcpus` (default 64; an H24 quota), per class `max_concurrent`, optional
    per repository. Admission is FIFO per workspace; when capacity is short, workspaces are served round-robin by vCPU
    so none starves another.
14. **Capacity:** runner pools per (location, class, image) whose targets follow 30-minute EWMA demand (H31 decision
    48), min 0, max set by staff. No room → the job stays `waiting` (still queued at the provider) and staff get
    `vms.capacity_short`.
15. **Timeouts:** waiting at most 24 h (the provider's own limit; then `expired`); a runner machine lives at most the
    class's `max_job_hours` (+ hold); a machine that does not poll for its assignment within 3 minutes, or prints a
    known kernel-panic line on its serial port, is replaced once.
16. **Reconcile** every 60 s: tracked jobs against the provider API (`GET /repos/{o}/{r}/actions/jobs/{id}`; GitLab
    `GET /projects/{id}/jobs/{id}`), machines against jobs (orphans destroyed, missing runners re-provisioned); every
    5 minutes the GitHub App's delivery log is read and failed `workflow_job` deliveries are redelivered once.

### 3.6 Images

17. **Runner images** are H31 VM images from the spec 020 pipeline (`ci-ubuntu-24.04`, `ci-ubuntu-26.04`, x86_64 and
    aarch64): Docker Engine + buildx, git and git-lfs, common toolchains (Node LTS, Python, Go, Rust, Java), the GitHub
    runner and GitLab Runner binaries (both MIT) pinned, and `ever-one ci-boot`. Built weekly by booting the base image
    with the install scripts and capturing it (H31 decision 40); acceptance = a fixed workflow suite (checkout, cache
    save/restore, Docker build, a service container) passing in every runner location before `stable`.

### 3.7 Caches

18. **The stock GitHub cache action works unchanged:** `ci-boot` serves a local cache endpoint on `127.0.0.1:51123`
    that speaks the cache service protocol (create entry, finalize upload, get download URL), and the runner's
    job-started hook points the job's results URL at it; every other call passes through to the provider. Blobs move
    directly between the machine and the workspace's cache bucket through presigned multipart URLs
    (`crates/crypto::sigv4`, 32 MiB parts). **Scope** follows GitHub's rules: a job reads its own ref's and the default
    branch's caches and writes only its own ref; fork pull requests read only.
19. **Limits:** 10 GiB per repository (a class may raise it to 100 GiB, billed as object storage), entries unused for
    7 days evicted, LRU beyond the limit.
20. **GitLab** uses its runner's S3 cache with per-job credentials scoped to `projects/<id>/` (H34 scoped credentials,
    6 h).
21. **Storage:** one H34 bucket per workspace in the service workspace (`ci-cache-<ws>`); without H34, an
    operator-configured S3-compatible endpoint (`ci.cache.s3`).

### 3.8 Security

22. A fresh VM per job, destroyed after it (no reuse, no shared disk). Runner machines sit on a per-workspace H32
    network whose firewall allows no inbound and all outbound except 25/tcp; they reach One only through the runtime
    API with their own token. Egress addresses of runner locations are published (`kind: ci`) at H32's public `GET
    /v1/networks/egress-ranges` (H32 decision 23a) for allow-lists.
23. **Fork pull requests** run on private repositories (forks there are collaborators) and are refused on public
    repositories unless enabled per repository; fork jobs never write caches.
24. **Debug holds** (`hold_on_failure`) keep a failed job's machine for the class's minutes, reachable through the
    serial console or SSH with the workspace's keys (`vms:console` on the CI project), billed as runner time.

### 3.9 Billing

25. **Meter `CiRunnerVcpuMinutes`** (`ci_runner_vcpu_minutes`): vCPUs × minutes from the job's `started_at` to its
    `completed_at` (provider timestamps), **rounded up to the whole minute per job**; boot, pool and teardown time are
    Ever's. Price = the class family's VM rate at cost (H31 decision 50). Usage id `ci:<job id>`. Holds bill as runner
    time. The container substrate emits no CI usage (the workspace's node is already billed under management). The
    usage page breaks minutes down by repository and workflow.
26. **Gate:** new `GatedWork::CiJob` (standing + plan) at admission; a spend-cap pause stops admissions (waiting jobs
    then expire) and never stops a running job.

### 3.10 Surfaces

27. **Actions:** `ci.installations.link|unlink`, `ci.repos.enable|disable`, `ci.gitlab.bind|unbind`,
    `ci.classes.create|update|delete`, `ci.jobs.list|get|cancel|console`, `ci.limits.set`. Cancel destroys the runner
    machine (the job fails at the provider). Permissions `ci:read`, `ci:manage`, `ci:cancel`. Topic `ci` (`job id,
    repo, workflow, class, state, queued_at, started_at, minutes`). Console page "CI runners": installations and
    repositories, classes, a live job list, minutes by repository.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/ci` | T4 | new: `p_ci`, classes, `ci.job`, admission, runtime and cache APIs, reconcile, billing |
| `crates/contracts/ci` | T1 | new: `CiProvider`, `RunnerSubstrate`, job/class/label types |
| `crates/plugins/ci-github` | T4 | new: App, webhooks, JIT configs, delivery log redelivery |
| `crates/plugins/ci-gitlab` | T4 | new: bindings, job webhooks, runner registration and deletion |
| `crates/plugins/ci-fake` | T4 | new: in-memory GitHub and GitLab doubles (webhooks, JIT, jobs, delivery log) |
| `crates/github-app` | T2 | new: App JWT, installation tokens (moved from `vcs-github`) |
| `crates/plugins/vcs-github` | T4 | uses `crates/github-app`; behaviour unchanged |
| `crates/contracts/billing` | T1 | `CiRunnerVcpuMinutes`, `GatedWork::CiJob` |
| `crates/server` | T5 | binary role `ever-one ci-boot` |
| `packages/plugins/ci` | — | CI runners page |

## 5. CLI

`ever-one ci installations list|link|unlink`, `ever-one ci repos list|enable|disable`, `ever-one ci gitlab
bind|unbind`, `ever-one ci classes list|create|update|rm`, `ever-one ci jobs list|show|cancel|console`, `ever-one ci
limits set`. `--json`; exit codes 0/1/2.

## 6. Acceptance criteria

- **A-H33-1** On `ci-fake`: `workflow_job queued` → machine → JIT config delivered once → job runs → machine destroyed
  → one usage event `ci:<job id>` with minutes rounded up (property test on the rounding).
- **A-H33-2** The label table: accepted and ignored label sets, one class per job.
- **A-H33-3** 60 jobs under a 64-vCPU limit never exceed 64 running vCPU; FIFO per workspace; round-robin fairness
  across two workspaces under scarce capacity (property test).
- **A-H33-4** JIT configs and GitLab tokens are delivered exactly once and then absent from the database, logs and
  events (planted-value controls); a runtime token is refused for another machine or job.
- **A-H33-5** The stock cache action round-trips unchanged (live tier); scope rules hold (default-branch read,
  own-ref write, fork read-only) with controls; 7-day eviction on the fake clock.
- **A-H33-6** GitLab: a tagged job with `image:` runs; the runner is deleted after; its cache credentials cannot read
  another project's prefix (control: its own prefix reads).
- **A-H33-7** A lost delivery is recovered within 5 minutes; orphan machines are destroyed; an idle assigned runner is
  destroyed after 10 minutes.
- **A-H33-8** A runner machine accepts no inbound connection and reaches only the runtime API on One (probe matrix
  with a control); it is gone after the job (inventory).
- **A-H33-9** A fork job on a public repository is refused (control: the opted-in repository runs it).
- **A-H33-10** The container substrate runs a job on `node-sandbox` with no CI usage, and cannot be chosen for a
  platform target.
- **A-H33-11** Boot failure replaces the machine once; waiting jobs expire at 24 h; runners stop at `max_job_hours`.
- **A-H33-12** A spend-cap pause stops admissions and leaves running jobs alone.
- **A-H33-13** `vcs-github`'s whole suite passes unchanged after the `crates/github-app` move.
- **A-H33-14** Every action is reachable on REST, CLI, MCP and console; the topic carries only allow-listed fields.

## 8. Not in this spec

Windows and macOS runners; GPU runners; other CI systems (Forgejo/Gitea Actions arrive with H08's providers through
the same contract); building apps One deploys (H11); a container-layer cache service; static per-workspace egress
addresses; moving Ever's own builds off the platform's own CI build pool.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H33-1 | Substrate (H31 VMs or H05 containers) | VMs by default and always on platform capacity; containers only on a workspace's own nodes. |
| Q-H33-2 | GitHub Apps for deploys and runners | Two; the runner App asks for runner permissions only. |
| Q-H33-3 | Free CI minutes | None in v1; plans' included runner time covers consoles and tasks only. |
| Q-H33-4 | Rounding | Up to the whole minute per job, from job start to job end. |
| Q-H33-5 | Default concurrency | 64 vCPU per workspace. |
| Q-H33-6 | Cache size and eviction | 10 GiB per repository, 7 days unused. |
| Q-H33-7 | Fork pull requests on public repositories | Refused unless enabled per repository. |
| Q-H33-8 | CI of Ever's own repositories | On the fleet's CI builder pool, not on these runners. |
| Q-H33-9 | Label naming | `ever-<vcpus>[-arm][-ubuntu-<version>]`. |
| Q-H33-10 | Maximum job length | 6 h default, 24 h maximum. |

## 10. Constitution check

I (`ci` + provider plugins + a fake; substrates behind a contract) ✓ · II (runner binaries MIT, operated in VMs;
linked crates MIT/Apache) ✓ · III (no job content stored; credentials one-time; billing by time, never a cut) ✓ · IV
(job states live) ✓ · V (warm-pool start ≤ 30 s budget) ✓ · VI ✓ · VII (fakes for both providers; planted-secret and
probe controls) ✓ · VIII (optional plugins) ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓.
