# Builds

How Ever One turns a resource's source into an image. This page describes what the build contains
today: the build program, reuse of an identical build, the cache, limits, the build's log, where
builds run, the build settings of a resource, its variables and secrets, and the API. Spec 032
still adds multi-architecture builds on several builders and more providers.

## What a build is

A build makes the image of one resource at one commit and pushes it to the workspace's registry.
It starts from the API (`builds.start`) or from a deployment's build step, and runs as the durable
program `builds.run`:

1. **admit** — a workspace runs at most 4 builds at once; more wait their turn. At most 50 builds
   may wait or run (`429` beyond).
2. **plan** — the build's fingerprint is computed (below). When an earlier build of the resource
   with the same fingerprint succeeded and was signed, and retention has not deleted its images
   (see [Image registries](registry.md#retention)), the build is **reused**: it ends at once
   with that build's images, signature, SBOM summary and `reused_from`, and no builder runs.
3. **schedule** — the build is placed on a builder (below) and takes one of its slots.
4. **build** — the builder checks out the commit with a credential leased for this one checkout,
   builds the Dockerfile, and pushes the image with a grant for the resource's repository (and its
   cache repository) only. Its log is read as it comes (below).
5. **attest** — each image is signed with the workspace's key; the signature is read back from the
   registry and verified, and the build keeps where it is (`signature_ref`). A registry that cannot
   store signatures fails the build. See [Image registries](registry.md#signatures). The builder
   attaches an SPDX SBOM and a SLSA provenance statement (`mode=max`) to the image, and the build
   keeps the SBOM in brief as `sbom_summary`: `format` (`spdx-json`), `packages`, and `licences`
   (how many packages carry each licence; `unknown` for none stated, at most 100 names, the rest
   under `other`). An image without an SBOM fails the build with `attest:`.
6. **record** — the digests are stored, the slot frees, and the builder is remembered: the
   resource's next build prefers it, because its cache is warm.

A cancel stops that build only and frees its slot. A build that runs past its time limit
(`timeout_minutes`, 30 by default, at most 120) is stopped and fails with `timeout:`.

### Reuse

The fingerprint is a SHA-256 over the commit, the source's root directory and overlays, the
strategy and its options (Dockerfile, context, target, how secrets reach it), the build arguments
(the predefined `EVER_ONE_*` values left out: they change every build), each build secret's pinned
version (never its value), the platforms, and what builds the Dockerfile. Any change to one of them
builds again. A secret whose backend keeps no versions (an Ever Zero project's secret) does not
change the fingerprint when its value changes: `force: true` builds again.
`builds.start` with `force: true` builds even when a reusable build exists; `no_cache: true` builds
without reuse and without the cache.

### Cache

Besides each builder's local cache, a build reads and writes a registry cache next to its images,
in the same registry: `<registry>/<repository>/cache:<branch>` (`/` and other characters a tag
refuses become `-`). It also reads the `main` branch's cache. A stack's part keeps its own
(`<branch>-<process>`), and a `buildpacks` build keeps its lifecycle's cache in the same
repository, under the tag with `-cnb` after it. The build's grant opens the cache repository, and
every builder refuses a cache reference the grant does not open. An **untrusted** build
(`untrusted: true`, for a change from a fork) reads the cache and never writes it: its grant opens
the cache for pull only, and an untrusted `buildpacks` build reads none. A `no_cache` build's
grant opens no cache.

### Untrusted builds and the registry

What a grant opens binds One and every builder. Whether it binds the credential too depends on
the registry. The built-in registry and `acr` mint a token for exactly the grant's repositories, so
an untrusted build's credential can only push its image and read the cache. The other kinds hand
out a credential the grant's scopes do not narrow: a generic `oci` registry (GHCR, Harbor, GitLab,
Quay, Docker Hub) the row's own user and password, `ecr` an account-wide password that lives 12
hours, and `gar` an access token for the service account. Once out of its builder, such a
credential could push the cache and the images that trusted builds read (`cache:main` among
them), and the Dockerfile's `FROM` could pull any image the account can read.

So an untrusted build whose images would go to one of those registries is refused when it is
planned, before any credential is leased or minted for it, and again just before its grant is
minted, should the push registry have changed in between. It fails with a message that names the
registry. Trusted builds there run as before. An untrusted preview whose template builds from
source is refused before any instance is made (`untrusted-registry`; see
[Previews](previews.md)). The push registry is the workspace's, so switching it moves the
workspace's trusted builds too; a separate workspace keeps them apart. The route for each provider:

| The workspace pushes to | Untrusted builds (forks' changes, untrusted previews) |
|---|---|
| The built-in registry (provider `builtin`) | Run. |
| Azure Container Registry (provider `oci`, flavour `acr`) | Run. |
| GHCR, Docker Hub, GitLab, Quay, Harbor or another OCI registry (provider `oci`) | Refused. Make the built-in registry or an `acr` registry the workspace's default push registry; with no default, builds push to the built-in registry. |
| Amazon ECR (flavour `ecr`) | Refused; the same route. |
| Google Artifact Registry (flavour `gar`) | Refused; the same route. |

### Limits

On Ever-managed builders a build gets 4 vCPU, 8 GiB and 50 GiB of scratch space. When a build runs on the
resource's own target, its log starts with a warning saying so, and the builder is told to cap it to
half the target's CPU and memory: on a server, the agent starts its BuildKit with half the server's
CPUs and memory (at least 1 GiB) when no other build is using it.

### Billing

- **Ever-managed builders:** a build there is machine time. It records one usage event on the
  meter `RunnerSeconds` when it ends, whatever its outcome:
  - id `build:<build id>` (a replayed step records it once);
  - source `builds`, detail `builder:4cpu-8gib`;
  - quantity: its seconds from start to end, at least one.

  Before it starts there, the plan is asked (`TaskStart`): a team on hold, or one whose standing
  refuses new work, gets a failed build saying `billing:` and why.
- **The workspace's own builder nodes, clusters and targets:** builds there add nothing, since
  their servers' time is metered already. People's builder time (`BuilderSeconds`) is
  unchanged.

### The build's log

Every line is redacted before it is kept: the clone credential, the push grant and every build
secret the job holds are replaced by `[redacted:NAME]` (also in base64 and URL-encoded forms), and
so are the message a builder gives when a build fails and the words of a builder's errors (the
kind of error stays in One's words). The licences its SBOM names are kept only as SPDX licence
expressions holding no secret value, and, where the build's values are not held (below), only
those made of ids on the SPDX licence and exception lists; any other (a `LicenseRef-` id, a
token) is counted as `unknown`. A server's agent also
replaces the job's secret values in the lines it sends (not in step names or a failure's message);
a cluster's build step does not. Each start of a build composes its job anew (another push grant,
another clone token), and the builder runs whichever start it took. The server that composed a
job holds its values in memory only, and redacts the build's text only when it holds the job of
every start of the build. A server that does not hides what the build prints, each page kept as
one line saying how many lines it hid, and the failure's message too. That happens after the
server restarted while the build ran, when another server of an installation that runs several
polls the build (each poll may land on any of them, so most of the pages are hidden there),
when a start of the build ran on another server, and, once, during the upgrade that brings this
count, for a build a server running the version before had tried to start, at any of its starts.
It also happens when the server could not count a try of the build's start, before composing its
job: its database did not answer three times in a row, a quarter of a second apart.
An image the builder reports in a repository the build does not push to fails the build.
A build keeps at most 50,000 lines and 20 MiB: the first 5,000 lines and the
latest 45,000, with one marker line between saying how many were dropped. The kept lines go to the
logs as `build` records (`attributes.build_id`): the head as it arrives, the tail and the marker
once the build ends, in order, written after the build's step rather than inside it (best effort;
the build's own log is the record). The last 200 lines stay on the build for notifications. `debug: true` adds BuildKit's plain progress. A build that fails says why in words a person can
act on (`no-builder: …`, `source: …`, `build-failed: …`).

## Where builds run

Never on Ever One's own servers. A build goes to the first of these that has a builder for the
architectures it needs:

1. the workspace's **builder nodes**;
2. a **builder cluster** the workspace attached;
3. **Ever-managed builders**;
4. **the target the resource runs on**, with the build capped.

When the builders of the first such group are all busy, the build waits for a slot there rather than
going further down the list. Within the group, the builder that last built the resource comes first,
then the least loaded one.

The installation setting `builds.placement` decides how far down the list a build may go:

| Setting | Builder nodes and clusters | Ever-managed builders | The resource's target |
|---|---|---|---|
| `own` | yes | no | no |
| `ever` | yes | yes | no |
| `target-fallback` (default) | yes | yes | yes |

A workspace with no builder a build may use gets a failed build saying `no-builder:` and what to
add.

### Local mode (no registry)

The installation setting `builds.registry: local` builds without a registry, for an installation
whose resources run on single servers of their own. The image never leaves the server that runs
it:

- A build runs on the resource's own server, through its agent, whatever `builds.placement`
  says. It makes that server's platform only.
- **Refused, in words:**
  - a resource placed nowhere;
  - one placed on a pool (each of its servers would need the image);
  - one on a Kubernetes cluster or a platform target (they need a registry);
  - a server whose agent does not build;
  - a `buildpacks` build (its lifecycle publishes to a registry).
- The build writes the image as a tarball to a folder of the build's on the server's disk
  (`/var/lib/ever-one/build-out/<build>`). The agent loads it into the server's container engine,
  labelled `ever.managed`. The build succeeds only once the image is loaded. A tarball that does
  not load fails the build on the builder.
- The release names the image `ever.local/<workspace>/<resource>@sha256:<id>`, the id the engine
  gave it. The agent never pulls such an image.
- A local image carries no SBOM and is not signed (there is no registry to hold the signature),
  so an environment that requires signatures refuses it.
- There is no registry cache either: each build starts from the server's own `BuildKit` cache.
- **Rollback** reaches the images the server's prune keeps: the current release and the
  workload's rollback set. Older local images are removed like any other image an apply named.

### Builds on servers

A server whose agent has a container engine can build. Its agent reports a `build` capability
(BuildKit, and its slots: half the server's CPUs, from one to eight). Give a server the `build` role
(`PUT /v1/compute/servers/{id}/roles` with `{"roles": ["run", "build"]}`) to make it one of the
workspace's **builder nodes** (its target carries the label `ever.role=builder`). A server without
the role builds only the resources placed on it, with one slot, under `target-fallback`.

On the server, the agent runs:

- **`ever-buildkitd`**: BuildKit v0.27.1, by digest. Its state and cache are on the volume
  `ever-buildkit-state`, and it frees cache above 20 GB. For now it runs privileged; rootless
  BuildKit comes later.
- **`ever-build-<id>`**, one per build: the builder image. It reads the job from a read-only file
  under `/run/ever-one/build` (memory on most hosts: credentials and secrets never reach a disk or
  the container's environment) and talks to BuildKit over its socket. It never sees the container
  engine's socket, and runs with every capability dropped, as user `10001` (the job file is that
  user's, BuildKit's socket that group's), with a memory-only folder for credentials.

No command to the server carries a secret. Ever One sends the build's id and a one-time lease; the
agent asks for the job with the lease over its own link, and Ever One answers only the server the
build was placed on, until the build's first events and for at most 15 minutes.

The builder image runs `ever-one build-step`:

1. **Checkout.** A Git commit is fetched shallow (by its id; by the branches when the server does not
   serve a commit by id), with submodules and LFS objects when the source asks. The clone's
   credential is passed to `git` as configuration for the clone's host only, or as an SSH key with
   the host keys it pins; it never appears in an argument. An upload is fetched by its presigned
   URL and checked against its SHA-256.
2. **Dockerfile.** Strategy `dockerfile` builds the repository's, in place. Strategies `detect` and
   `static` write one with the detector, from the checkout and the resource's commands, port,
   output directory and fallback, in a folder beside the checkout, even when the directory has a
   Dockerfile of its own (the strategy is the builder asked for); the detector's `.dockerignore`
   is used when the build context has none. Strategy `buildpacks` writes one that runs the
   buildpacks lifecycle (below).
3. **`buildctl`.** One `buildctl build` with the build arguments, the platforms, the target, the
   cache imported from the registry and exported to it (`mode=max`; never by an untrusted build),
   an SBOM and a provenance attestation, and the push of every tag. Each secret is
   `--secret id=<NAME>,env=…`: its value is in the environment of the `buildctl` process alone.
   The registry login is written to the memory-only folder and removed when the build ends.
   A build with secrets is first built into a folder of the client and checked (below); only a
   clean image is pushed, built again from the cache it just filled.
4. **Read-back.** The pushed index is read from the registry with the build's grant: its platform
   images, and the SBOM attestation's summary for the first platform.

BuildKit's progress becomes the build's events: each step once when it starts and once when it ends
(cached, done with its duration, or failed), the steps' output as lines, warnings, and with "debug"
the progress of pulls and pushes. A failed step fails the build with BuildKit's words; a failed
export or push is the push's fault.

The client prints its steps, pushed digests and outcome as JSON lines; the agent turns them, and
every other line, into the build's events, replacing the job's secret values by their names. The
agent ends a build that runs past its timeout or is cancelled, and fails one whose client exits
without an outcome. It removes the client and the job file at once, and keeps an ended build's
events for an hour. A restarted agent finds a build's client and reads its log again.

A cache prune runs `ever-one build-step prune` in a client container: a workspace's prune frees all of
the server's cache (a server builds for its own workspace only); a resource's frees what no build
uses (BuildKit does not keep a resource's cache apart); the weekly policy keeps 14 days and 20 GB.

A registry with a certificate authority of its own (its `ca_bundle`, set with the registry) is
trusted for the builds that push to it: the job names the authority by registry host, never as a
build argument and never in an image. On a server, the agent writes BuildKit's configuration
(`/etc/buildkit/buildkitd.toml`, mounted read-only) to trust it, and makes BuildKit again while no
build runs; a build that needs an authority BuildKit does not trust yet waits (`busy`) for the
builds it runs to end. An authority stays trusted on that server for later builds. The client
trusts it for its login to the registry (`buildctl --registry-auth-tlscontext`) and for the
read-back.

The builder image is the `build-step` stage of One's Dockerfile (`deploy/docker/one/Dockerfile`,
`--target build-step`). One's image pipeline publishes it beside One's image, from the same
commit: `ghcr.io/ever-co/ever-one-builder`, tagged `dev`, `stage` or `prod` by branch and
`sha-<commit>`. Set it with
`ONE_BUILDER_IMAGE` (or the `builder-node` plugin's `client_image`), by digest; `ONE_BUILDKIT_IMAGE`
changes BuildKit's. Until a builder image is set, servers are not offered as builders.

### Builds on Kubernetes clusters

A cluster the workspace attached ([Kubernetes](kubernetes.md)) takes builds once it is **marked
for builds**: its target carries the label `ever.role=builder`, as a builder node does. Add
`ever.untrusted-builds=true` too to let it run untrusted builds (a fork's). The cluster is offered
to the scheduler as a builder cluster with 4 slots (plugin setting `slots` of
`builder-kubernetes`), for the architectures its nodes have. It needs Kubernetes 1.29 or later
(builds use a native sidecar), and the published access, which binds Ever One's workloads role in
the namespace `ever-builds`.

A build is one pod in `ever-builds`, named `ever-build-<build id>`:

- **`buildkitd`** is `BuildKit` rootless (`moby/buildkit:v0.27.1-rootless`, by digest; plugin
  setting `buildkit_image` or `ONE_BUILDKIT_ROOTLESS_IMAGE` to change it). It runs as a native
  sidecar, without a process sandbox, with seccomp and AppArmor unconfined as rootless `BuildKit`
  needs. It listens on the pod's loopback only, so only the pod's own containers reach it. The
  build's CPU and memory limits are its limits.
- **`step`** is the builder image (`ONE_BUILDER_IMAGE`) running `ever-one build-step`, as on a
  server. It runs as user 10001 with every capability dropped. It reads its job from a Secret the
  pod owns and keeps credentials in a memory-backed folder.

The pod mounts no service account token, runs at most the build's timeout, and lands on a node of
the build's first platform's architecture. The build's log is the step's output, read through the
API server. Canceling ends the build at once and deletes the pod with a 5-second grace (the Secret
goes with it). An ended build's pod stays for its events and is removed by a later build's start
three hours after it was made. The cache is the registry's
only, so a prune has nothing to free on the cluster. The cluster's credential stays with the
`kubernetes` plugin: the builder asks it for a client and never sees the credential.

## Variables and secrets

A build gets its resource's variables of the build phase (`phase: build` or `both`, see
`docs/platform/variables.md`) and the predefined `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF` and
`EVER_ONE_BUILD`. Plain values are build arguments (`ARG`); the build block's `build_args` win
over a variable of the same name. Secret values are build secrets: never a build argument, never
in the container's environment, never a file of the build context. A name that is both a build
argument of the build block and a secret fails the build. Names starting with `DOCKER_` or
`BUILDKIT_` are left out: they steer the build engine.

A Dockerfile reads a secret by mounting it:

```dockerfile
RUN --mount=type=secret,id=NPM_TOKEN,env=NPM_TOKEN npm ci
```

With `secrets_mode: rewrite`, the builder builds a copy of the Dockerfile in which every `RUN`
mounts every secret as a variable of its own name, so a Dockerfile that reads `$NPM_TOKEN` works
unchanged. The repository's Dockerfile is not changed; comments, continued lines and
here-documents are read as BuildKit reads them, and a secret a `RUN` mounts already is not
mounted twice.

Before a build with secrets is pushed, its image is checked for each secret's value: the image
config (environment, labels, history, entrypoint and command) and every text file under 1 MiB of
every layer. A value found fails the build with `secret-leak:`, the secret's name and where it was
(the config, or the layer and file), never the value; nothing is pushed. Values shorter than 6
characters are not looked for. The push builds the checked image again from the cache the check
filled: a `no_cache` build is fresh in the check and is not built fresh a second time. A secret
that cannot be read (its version gone) fails the build with `variables:` and its name.

## A resource's build settings

A resource that builds from a Git source (an `app` or a `stack`) takes a `build` block in its spec.
Every field is optional:

| Field | Default | What it is |
|---|---|---|
| `strategy` | `dockerfile` | How the image is made: `dockerfile` builds the repository's Dockerfile; `detect` writes one from what the repository is; `static` builds a site and serves its files; `stack` builds the services of a Compose file; `buildpacks` runs a Cloud Native Buildpacks builder (below). |
| `dockerfile_path` | `Dockerfile` | The Dockerfile, relative to the source's root directory. |
| `context` | the root directory | The build context, relative to the source's root directory. |
| `target` | the last stage | The Dockerfile stage to build. |
| `build_args` | none | Plain build arguments (at most 100). |
| `ssh` | `false` | SSH agent forwarding into the build: never offered, so only `false`. A Dockerfile reaches a private Git host with a build secret. Extra hosts (`extra_hosts`) are refused too: a build reaches other hosts by their DNS names. |
| `secrets_mode` | `mount` | How build secrets reach the Dockerfile: `mount` (the Dockerfile mounts the ones it uses) or `rewrite` (every `RUN` gets every secret, below). |
| `platforms` | `linux/amd64` | `linux/amd64`, `linux/arm64`, or both. |
| `timeout_minutes` | 30 | How long the build may run, 1 to 120. |
| `install_command`, `build_command`, `start_command` | detected | `detect` and `static`: commands in place of the detected ones (one line each; `static` has no start). |
| `output_dir` | detected | `static`: the directory the build leaves its files in, relative to the source's root directory. |
| `spa` | detected | `static`: a missing path answers `index.html` (a single-page app) rather than `404.html`. |
| `compose_file` | the first of `compose.yaml`, `compose.yml`, `docker-compose.yaml`, `docker-compose.yml` | `stack`: the Compose file, relative to the source's root directory. |
| `builder` | Paketo's `paketobuildpacks/builder-jammy-base`, pinned | `buildpacks`: the builder image, pinned by digest (`name@sha256:…`). |

```json
{ "source": { "kind": "git", "connection": "con_…", "repo": "acme/shop", "ref": { "branch": "main" } },
  "build": { "dockerfile_path": "docker/web.Dockerfile", "target": "runtime" } }
```

### Strategy `detect`

The detector reads the repository (at most 40 files and 2 MiB) and decides the language, framework,
package manager, versions, commands and port, then writes a Dockerfile for it:

| Language | What it reads | Start (by default) | Base image |
|---|---|---|---|
| Node.js (npm, pnpm, yarn, bun) | `package.json`, lock file names, version files | the `start` script | `node:<major>-bookworm-slim`, `oven/bun:<version>` |
| Python (pip, Poetry, uv, Pipenv) | `requirements.txt`, `pyproject.toml`, `Pipfile` | the framework's server (Django, FastAPI, Flask) | `python:<major.minor>-slim` |
| Go | `go.mod` | the binary of the root's or `cmd/<name>`'s main package | `golang:<major.minor>-bookworm`, run on `debian:bookworm-slim` |
| Rust | `Cargo.toml` | the release binary | `rust:<major.minor>-bookworm`, run on `debian:bookworm-slim` |
| Ruby | `Gemfile`, `config.ru` | Rails, or `rackup` | `ruby:<major.minor>-slim` |
| PHP | `composer.json` | `artisan serve` (Laravel), or PHP's server on `public/` | `php:<major.minor>-cli` |
| Elixir | `mix.exs` | `mix phx.server` (Phoenix), or `mix run --no-halt` | `elixir:<major.minor>` |
| Deno | `deno.json` | its `start` task, or `main.ts` | `denoland/deno:<version>` |

The version is the one the repository names (version files, `engines`, `go.mod`, `composer.json`,
`.tool-versions`), or a default. A `Procfile`'s `web` process wins over the detected start command.
The start command runs as `sh -c "<command>"`; a command with a line break is
refused. The same plan always gives the same Dockerfile, and the generator's revision joins the
build's fingerprint.

`builds.detect` shows what the detector makes of a resource's source and the Dockerfile it writes,
before any build: `POST /v1/builds/detect {resource, commit?}`. It reads the repository as you, so
it needs your access to the source's connection, and changes nothing. A `detect` build runs the same
detector on its builder, over its checkout. The resource's strategy is its setting, never refused
here: a strategy the source does not offer (`detect` on a static site, `static` with your own
`output_dir`) shows the Dockerfile the build makes, with no blocker. Beside the source's own
Dockerfile it adds a warning (`detect.builder_unavailable`): the strategy does not build from that
Dockerfile, so the build has only the resource's own commands, with no install step unless you set
one, and a `static` build also needs its `output_dir`. Set the strategy to `dockerfile` to build
from it. Once the resource has what its strategy builds with (an install command for `detect`, an
`output_dir` for `static`), the finding stays as information only.

`ever-one build detect [folder]` runs the same detector on a folder of your machine, offline:
it prints the plan and the Dockerfile (`--json` for both as JSON, `--root <dir>` for one app of a
monorepo). It skips dependency and build folders (`node_modules`, `target`, `vendor`, …) and reads
within the detector's budget. Exit codes: 0 a Dockerfile, 1 none (the reason is printed), 2 an
error.

### Strategy `static`

A `static` build runs the site's install and build commands (detected, or the settings') in a
Node.js stage, then copies the output directory into the `ever-one-static` image's `/srv`. The
detector finds the directory from the framework (`dist` for Vite, `out`, `build`, `public`), or
serves the files as they are when the repository is plain HTML. `output_dir` and `spa` in the
settings win over what is detected. A static resource is a normal workload: rollback and promote
work as for any image. Under `detect`, a repository the detector sees as a static site gets the
same Dockerfile. The `ever-one-static` image is the `static` stage of One's own Dockerfile
(`deploy/docker/one/Dockerfile`, `--target static`); One's image pipeline does not publish it yet.

The image runs `ever-one static`, which serves the folder on port 8080:

- `GET` and `HEAD` only; a folder answers its `index.html`, and `/about` answers `about.html`;
- precompressed `.br` and `.gz` files next to the originals, when the browser accepts them;
- `Cache-Control`: HTML `no-cache`; file names with a content hash (`index-B2x9fQ1a.js`) and the
  framework's asset paths (`/assets/*`) `public, max-age=31536000, immutable`; anything else
  revalidated;
- a path that does not exist answers `index.html` (200) for a single-page app, else the site's
  `404.html` (404);
- redirects from `ever-redirects.txt` in the output: one `from to [status]` per line, `#` for a
  comment, status 301 (default), 302, 303, 307, 308, or 200 to serve another path without a
  redirect. A `from` ending in `/*` matches a prefix, and `:splat` in `to` takes the rest;
- headers from `ever-headers.txt`: one `path Name: value` per line, a `path` ending in `*`
  matching a prefix.

Neither file is served, nor any hidden file (`.well-known` excepted). The server reads
`EVER_STATIC_DIR` (default `/srv`), `PORT` (8080), `EVER_STATIC_NOT_FOUND` (`spa` or `page`) and
`EVER_STATIC_IMMUTABLE` (space-separated paths); the generated Dockerfile sets the last two.

### Strategy `stack`

A `stack` resource runs several processes together. Its `stack` build reads the Compose file at
the commit, through the source's connection, and looks at the services named like the stack's
processes (other services are left out):

- A service with a `build` is built as its own build: a `dockerfile` build of its context
  (relative to the Compose file), with its `dockerfile` (relative to the context, default
  `Dockerfile`), `target` and `args` (over the block's `build_args`). Services built alike (the
  same context, Dockerfile, target and arguments) share one build. A part whose fingerprint
  built before is reused.
- A service with only an `image` is pulled. When the workspace has a registry for the image's
  host, the image is pinned to its digest now; otherwise the process keeps the image as the file
  names it.

The parts run as builds of their own, in parallel, under the workspace's limit of 4 at once. Each
is listed with `parent_id` (the stack's build) and `processes` (the ones it makes the image of),
is tagged `sha-<commit>-<process>` and `bld-<build id>`, keeps its own cache
(`<ref>-<process>`), and signs its own image. The stack's build runs on no builder itself and has
no signature of its own: it succeeds when every part
has, and its `images` name each process's image by digest (the release gives each process its
image); a part that fails fails the stack, and canceling the stack cancels its parts.

These are refused, with the service named: a build context outside the repository or a remote
one, an inline Dockerfile, SSH forwarding, extra hosts, a network other than the default,
`extends`, and `${…}` interpolation in a build field or argument (`$$` stands for `$`). A Compose
file holds one YAML document of at most 256 KiB and 64 services, nested at most 128 levels, with
at most 50,000 nodes (its scalars, lists, mappings and aliases). Anchors and merge keys (`<<`)
work: what the aliases add once copied may be at most ten times what the file writes, at least
50,000 nodes and 1 MiB of text for a smaller file, and never more than 100,000 nodes or 16 MiB. A
stack that merges one shared block into each of its services reads; a file past a limit is
refused with the limit's words, and a tag's text counts as text. A file holds at most 4 MiB of
text once its tags are spelled out (a `%TAG` directive's prefix counts at each tag that uses
it).

A value reads as the Compose reader that deploys the stack reads it. A value that is not what
its core tag says (`!!int x`), and an integer past 64 bits, are refused anywhere in the file.
Compose's own tags read as Compose reads them in one file: `!override X` is `X` (so
`build: !override {context: app}` builds `app`), and `!reset X` leaves its key out (a
`build: !reset …` is no build). Any other local tag is refused, naming it, and so are a merge
(`<<`) of a value under one of Compose's tags, one of them on a key, `!reset` on a list item or
on the whole file, a `!reset` key in a mapping that merges (`<<`), whatever the merge holds
(write the mapping out without the merge), and a `!reset` key written again in its mapping.

### Strategy `buildpacks`

A `buildpacks` build runs the [Cloud Native Buildpacks](https://buildpacks.io) lifecycle of a
builder image: the builder's buildpacks decide how to build the source (a Java project with Maven
or Gradle, a Node.js, Go or Python app, and so on) and the lifecycle publishes the image to the
registry itself. The default builder is Paketo's Jammy base builder (`linux/amd64`), pinned by
digest; `builder` names another, also by digest. Changing the builder makes the next build a new
one (the builder image is part of the fingerprint).

```json
{ "build": { "strategy": "buildpacks", "build_args": { "BP_JVM_VERSION": "21" } } }
```

- **How it runs.** The build step writes a Dockerfile that `BuildKit` runs. Its first stage starts
  from the builder image, copies the build context to `/workspace` and runs the lifecycle's
  `creator`, which pushes the image under every tag of the build. Its last stage holds only the
  lifecycle's report and the image's SBOM files, which `buildctl` writes to a folder of the build
  step. The repository's `.dockerignore` does not apply. Buildpacks read their exclusions from
  the repository's `project.toml`.
- **Variables.** The build's plain variables (`build_args` and variables of phase `build`) are the
  buildpacks' platform environment (`/platform/env`). A buildpack reads its `BP_*` settings
  there.
- **Credentials.** The registry credentials are a secret file only root can read. The lifecycle
  reads them as root and then drops to the builder's user for the buildpacks, so the source's own
  build cannot read them. The registries' certificate authorities reach the lifecycle the same
  way, added to `SSL_CERT_DIR`.
- **Cache.** A trusted build keeps the lifecycle's cache in the registry, under its cache
  reference's tag followed by `-cnb`. An untrusted build keeps none. A build without cache
  (`no_cache`) restores nothing from the previous image.
- **Signature and SBOM.** The image is read back by the digest the lifecycle reports, then signed
  like any other build's. The build's SBOM summary adds up the SPDX files the buildpacks wrote.
- **Refused.**
  - **Build secrets:** the lifecycle pushes the image itself, so One cannot check the image for
    the secrets' values before the push. Use a Dockerfile instead.
  - **More than one platform:** the lifecycle builds for the builder's own.
  - **Pushing to more than one registry.**

### Eject

`builds.eject` hands the generated Dockerfile over to you: `POST /v1/builds/eject {resource,
commit?}` writes it, with a `.dockerignore` for the language, to a new branch
`ever/eject-<first 12 of the commit>` of the resource's repository (in the source's root
directory), through the source's connection, and opens a change request to the default branch. It
answers the branch, its commit, the change request's number and address, and the Dockerfile. Once
the change is merged, set the resource's `strategy` to `dockerfile` to build from it and change it
as you like.

It needs `sources:write` as well as `builds:create`, since it writes to the repository. The source
must have a connection to write through. Ejecting the same commit twice is refused while its
branch exists, and so is a source that has a Dockerfile already (the build uses that one). Each
eject is in the audit log as `build.eject`.

`ever-one build eject [folder] [--root <dir>]` does the same on a folder of your machine, offline:
it writes the Dockerfile and the `.dockerignore` into the folder (into `--root` for a monorepo's
app). It keeps files that are there already unless `--force`, which writes them again from the
folder's other files. It prints the detection's warnings and findings first. A detection that is
not ready because of what it read (a blocker, or a manifest or file it could not read:
`detect.manifest_unreadable`, `detect.file_unreadable`) writes nothing: a Dockerfile made from a
reading that missed a file may build something other than the folder; free or fix the file and run
it again (`ever-one build detect` prints the Dockerfile it would write). So does a detection that
did not read all it asked for: its read budget ran out (`detect.budget_spent`: 40 files, 2 MiB,
10 s), or a file it asked for (a version file, the sample variables) was larger than a read allows
(256 KiB) and skipped (`read.skipped (<file>)`). So does a detection that looked at only part of
the folder (`detect.tree_truncated`: more than 5 000 entries, or its walk cut at its limit or its
time): a manifest past the cut was never seen. A deploy flow shows that finding in its plan to the
person who confirms it; eject writes without a review. Both commands stop walking and reading the
folder at about 10 s: the deadline is checked before each marker's look-up and before each
entry of a folder is read. The calls between two checks are not checked (opening the folder, an
entry's type and size, the look-up of a marker's upper-case name), so the walk may run a little
past it. A read the folder's own deadline
refuses counts as the budget's time run out (`detect.budget_spent (time)`). What a deploy asks first
(a variable without a value, a port) does not change the Dockerfile: it is written, and the
command says what a deploy asks. Exit codes: 0 written, 1 nothing written (the reason is printed),
2 an error.

Images go to the workspace's default push registry (see [registry](registry.md)), in the repository
`<namespace>/<workspace>/<resource>`, lower case, tagged `sha-<first 12 of the commit>` and
`bld-<build id>`. The full reference is `registry/repository@sha256:…`.

## In the console

- **A resource's Build tab** (an `app` or a `stack`, with `builds:read`) shows its build settings
  and its builds, newest first, live. **Preview detection** shows what `builds.detect` makes of the
  source and the Dockerfile a `detect` build writes. **Build now** (`builds:create`) starts a build,
  without the cache when that switch is on, and opens its page. When the newest build succeeded,
  **Deploy** (`deployments:create`) deploys its commit through the resource's pipeline, which reuses
  that build's images rather than building again.
- **A build's page** (`/builds/<id>`) shows where and when it ran, its images by process, its
  signature and SBOM summary, and its log, read again every two seconds while the build runs.
  **Cancel build** (`builds:create`) stops a build that is queued, running or pushing.
- **Builds** (`/builds`) lists the team's image builds above the runner's tasks, 25 at a time.

## Actions and routes

| Action | Route | Permission |
|---|---|---|
| `builds.list` | `GET /v1/builds?resource=&before=&limit=` | `builds:read` |
| `builds.get` | `GET /v1/builds/{build}` | `builds:read` |
| `builds.start` | `POST /v1/builds` `{resource, commit?, force?, no_cache?, untrusted?, debug?}` | `builds:create` |
| `builds.cancel` | `POST /v1/builds/{build}/cancel` | `builds:create` |
| `builds.logs` | `GET /v1/builds/{build}/logs?after=&limit=` | `builds:read` |
| `builds.detect` | `POST /v1/builds/detect` `{resource, commit?}` | `builds:read` |
| `builds.eject` | `POST /v1/builds/eject` `{resource, commit?}` | `builds:create` and `sources:write` |
| `builds.cache_prune` | `POST /v1/builds/cache/prune` `{resource?}` | `builds:manage` |

`builds.logs` answers the kept lines after line `after` (0 for the start) and `next`: call again
with `after=next` to follow a running build.

`builds.cache_prune` frees the build cache of the workspace, or of one of its resources, on every
builder that keeps one (builder nodes; a cluster build's cache is the registry's). It answers the
bytes freed (`freed_bytes`) and the executors that could not be asked (`unreached`).

`builds:read` belongs to viewers and up, `builds:create` to members and up, `builds:manage` to
admins.

From a terminal, against a running platform (`ONE_URL`, `ONE_API_KEY`):

| Command | Action |
|---|---|
| `ever-one build <resource> [--no-cache]` | starts a build of the resource's current commit; prints its id |
| `ever-one builds list [--resource res_…] [--json]` | the workspace's builds, newest first |
| `ever-one builds logs <build> [--follow]` | the build's log; `--follow` reads until it ends |
| `ever-one builds cancel <build>` | stops it |

`ever-one build detect [dir]` and `ever-one build eject` read a folder of this machine, offline
(above).

## Events

On the realtime topic `builds:<workspace>`:

- `build.queued` and `build.started`;
- once a build ends: `build.succeeded`, `build.failed` or `build.canceled`.

Each event carries `id`, `resource_id` and `status`. An ended build's event also carries:

- `strategy`;
- `duration_ms`, from its start on a builder;
- `reused`: true for a build reused from an identical one, which also names `reused_from` and
  has a duration of 0;
- `error`, for a failure.

They never carry a credential.
