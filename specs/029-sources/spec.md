# Spec H08: Sources — Git repositories, images and uploads as the origin of every resource

**Parents:** [H01](../022-resource-model/spec.md) (decision 3: an `app` project's resources name their own sources),
[H02](../023-durable-programs/spec.md) (programs), [target architecture](../hosting/01-target-architecture.md) §6 ("Inputs:
a Git ref (H08), an uploaded archive, or nothing (image source)").

---

## 1. What this adds

Today a repository reaches One only as a Zero data repo: the watch reads one branch and pushes become `vcs.push` for
the `projects` plugin. Hosting needs every resource to name where its code or image comes from, to react to the
right pushes, tags, pull requests and image updates, and to hand a builder (H11) a short-lived, read-only checkout.

| Piece | Where |
|---|---|
| **The `sources` plugin**: workspace connections to Git hosts, the binding index (resource → repo, ref, paths), routing of pushes, tags and pull requests, watch paths, skip markers, image watches, uploads, generic-Git polling, checkout leases | new plugin `crates/plugins/sources`, schema `p_sources` |
| **The source block** of a resource spec (`git`, `image`, `upload`, `inline`, `none`), shared by the `app`, `static` and `stack` kinds | `crates/contracts/resources/schema/source.schema.json` |
| **VCS contract growth**, all as default methods so existing providers compile unchanged: clone credentials, tree listing, ref resolution, commit info, pull-request info, author permission, webhook install, deploy keys; events `vcs.tag`, `vcs.pull_request`, `vcs.package_published` beside `vcs.push` | `crates/contracts/vcs` (extended) |
| **GitHub and GitLab grown**: tag pushes, pull/merge requests, package events; several installations per workspace; a workspace's own GitHub App (manifest flow, GitHub Enterprise Server); GitLab project deploy tokens for clones | `vcs-github`, `vcs-gitlab` (exist) |
| **New providers**: Bitbucket Cloud; Gitea, Forgejo and Codeberg; any Git server over HTTPS or SSH | `vcs-bitbucket`, `vcs-gitea`, `vcs-git` (new) |
| **Image sources**: tag, digest and semver tracking through H11's `image-registry` contract; registry webhooks | `sources` |
| **Archive uploads** and `ever-one deploy --dir` | `sources` + `storage` |
| **Overlays**: files added, replaced or removed after checkout, without forking the repository | `sources` + H09 file variables |

## 2. User scenarios

1. **Deploy from a GitHub repository (P1).** An org admin links the Ever One GitHub App installation of `acme` to the
   workspace; a member binds `acme/shop`, branch `main`, to resource `web` in `production`. A push to `main` emits
   `source.changed { resource: web, commit }`; the builder receives a lease for exactly `acme/shop` at that commit.
   *Test:* `vcs-fake` push → event → lease; the fake asserts the lease is one repository, read-only, ≤ 60 minutes.
2. **A monorepo (P1).** `apps/api` and `apps/web` are bound with their own `root_dir` and `watch_paths`
   (`apps/web/**`, `packages/ui/**`). A push touching only `apps/api/src/main.rs` changes only `api`. *Test:* property
   test over random file lists; a payload without file lists falls back to compare, and to "changed" when compare is
   unavailable (the conservative fallback of rule R54).
3. **A self-hosted Forgejo (P1).** A workspace registers `https://git.acme.dev` with an OAuth application, binds a
   repository; One creates the webhook with its own secret and adds a read-only deploy key for clones. *Test:* Gitea
   and Forgejo containers in CI: signature verified, bad signature refused, clone with the deploy key.
4. **Any Git server over SSH (P1).** `ssh://git@git.internal:2222/team/app.git` with a generated deploy key; the host
   key is pinned on first contact (or pasted before it); new commits are found by polling every 2 minutes or by the
   generic webhook. *Test:* `sshd` + bare repository container; a changed host key is refused.
5. **Track an image (P1).** Resource `grafana` from `docker.io/grafana/grafana` with `track: semver "^11.2"`; a new
   `11.3.1` tag emits `source.image_updated` once with its index digest; `12.0.0` does not. *Test:* `registry-fake`
   tag stream; every poll is a `HEAD` request.
6. **Deploy a folder from a laptop (P1).** `ever-one deploy --dir . --resource web` packs the folder (honouring
   `.gitignore` and `.everignore`, leaving out `.env*`), uploads it, and H11 builds it. *Test:* packer fixtures; the
   malicious-archive set is refused.
7. **Release by tag (P2).** `api` in `production` deploys only tags matching `v*`; branch pushes do nothing. *Test:*
   tag events from every provider's fixtures.
8. **Bitbucket (P2).** A workspace access token, a webhook created with a secret, pull requests normalised. *Test:*
   recorded fixtures; the live tier against a real workspace.

## 3. Decisions

### 3.1 Ownership and model

1. **A new plugin `sources`** owns workspace connections, the binding index, routing, uploads and image watches. It
   depends on no plugin: it calls Git hosts through `VcsProviders`, registries through H11's `ImageRegistries` slot,
   storage through `Storages`, and learns resource changes from the `resources` topic events (H01). Personal links (the
   person's own GitHub/GitLab tokens, rule R56) stay in the provider plugins.
2. **Source kinds** (the `source` block of a resource spec, validated by the contract schema):
   `git { connection, repo, ref, root_dir, watch_paths[], clone {...}, overlays[], auto }`,
   `image { registry, repository, tag | digest, track }`, `upload { upload_id }`,
   `inline { dockerfile | compose }` (≤ 64 KiB, built by H11), `none` (databases and catalog services whose kind owns
   the image). `zero` is reserved for H21. A resource has exactly one source.
3. **Connections are workspace-owned**: `p_sources.connections (id con_…, workspace_id, host, kind, label,
   external_ref, base_url, internal_url, credential_sealed, status, created_by)`. Credential kinds: GitHub
   `installation { id }`, `token { value, refresh, expires_at }`, `basic { user, password }`, `ssh_key { private, public,
   known_hosts }`, `oauth_app { client_id, client_secret }`, `none` (public repositories). Credentials are sealed with
   `crates/crypto` `Sealer`, row-bound associated data, declared in `sealed_columns` (rotated by `ever-one reseal`).
   Providers are stateless for connections: `sources` passes the credential in a `SourceCx` per call and stores a
   refreshed one when a provider returns it.
4. **Linking needs proof.** Linking a GitHub installation requires the linking person's own token to list that
   installation (GET user installations); linking GitLab, Bitbucket and Gitea needs a token that passes `whoami` and
   sees at least one repository. A connection serves only its workspace: a binding names a `con_…` of the same
   workspace, so an installation linked elsewhere is never usable here (for hosting, one installation never serves every
   workspace; Zero watches keep their own rule).
5. **Bindings** are an index mirrored from resource specs: `p_sources.bindings (resource_id PK, workspace_id,
   project_id, environment_id, connection_id, host, repo_owner, repo_name, repo_external_id, ref_kind
   (branch|tag|commit), ref_value, root_dir, watch_paths text[], skip_markers bool, auto (push|tag|off), last_seen_sha,
   poll_interval_s, next_poll_at, health, updated_at)`. They are matched by the host's stable repository id
   (GitHub `repository.id`, GitLab project id, Bitbucket UUID, Gitea id) so a rename or transfer keeps the binding;
   a vanished repository or revoked access sets health `unavailable`, pauses triggers and emits `source.unavailable`.

### 3.2 Git providers

6. **Contract additions** (`crates/contracts/vcs`, every one a default method answering `Unsupported`):
   `clone_credential(cx, repo, ttl) → CloneCredential { url, auth (header | ssh key | none), expires_at }`;
   `list_tree(cx, repo, ref, path, limit) → [TreeEntry { path, kind, size }]` (cap 20,000 entries);
   `read_blob(cx, repo, ref, path, max_bytes)`; `resolve_ref(cx, repo, ref) → sha`; `commit(cx, repo, sha) →
   CommitInfo { message, author_name, authored_at, url }`; `tags(cx, repo, page)`; `pull_request(cx, repo, n) →
   PullRequestInfo`; `author_permission(cx, repo, login) → admin|write|read|none|unknown`; `ensure_webhook(cx, repo,
   events) → HookRef`; `add_deploy_key(cx, repo, public_key, read_only)`; `refresh(cx) → Option<Credential>`.
   A `vcs-conformance` kit in the contract crate runs the same scenarios against every provider.
7. **GitHub** (`vcs-github`): clones use an installation token narrowed to the one repository with `contents: read`
   (exists for the watch), valid 60 minutes, even though the App itself holds `contents: write` and `pull_requests:
   write` (§7) for H07's GitOps pull requests, whose tokens are narrowed to the GitOps repository; `push` events with
   `refs/tags/*` become `vcs.tag`; `pull_request` becomes `vcs.pull_request`; `registry_package` (published) becomes
   `vcs.package_published`. A workspace may link several installations (one per organisation or user). A workspace may
   also register **its own GitHub App** through GitHub's manifest flow (`/v1/vcs-github/apps/manifest`), for GitHub
   Enterprise Server (`api_base`, `web_base` per app) or for organisations that will not install the instance App; its
   webhooks arrive at `/v1/hooks/github/<app>` and are verified with that app's secret. The instance App stays the
   default.
8. **GitLab** (`vcs-gitlab`): the per-team hook also subscribes to tag push and merge request events. At bind time One
   creates a **project deploy token** (`read_repository`) with the person's token (needs Maintainer) and seals it on the
   connection; without Maintainer it falls back to the member token the watch uses, and the binding shows a warning.
   `internal_url` lets builders on a private network clone a self-managed instance by its internal address while the API
   is called on the public one.
9. **Bitbucket Cloud** (`vcs-bitbucket`): connection by a workspace or repository access token (scopes repository
   read, pull request read, webhooks) or the instance's OAuth consumer; webhooks are created by API with a secret and
   verified by HMAC-SHA256 (`X-Hub-Signature`); `repo:push` (branches and tags) and `pullrequest:*` are normalised.
   Clones use the access token over HTTPS.
10. **Gitea, Forgejo and Codeberg** (`vcs-gitea`, one provider): connection = base URL + OAuth2 application (scopes
    `repository`, `read:user`) or a personal access token; webhooks created by API (`X-Gitea-Signature` /
    `X-Forgejo-Signature`, HMAC-SHA256); clones use a read-only deploy key added by API (preferred) or the token;
    `internal_url` as for GitLab.
11. **Generic Git** (`vcs-git`): any `https://` or `ssh://` (or `user@host:path`) URL, with no credential, an HTTPS
    username + token, or a deploy key. New commits are found by polling (decision 21) or the generic webhook. Ref
    listing speaks the Git smart-HTTP `info/refs` protocol in Rust through `outbound::public`, or SSH through `russh`
    (Apache-2.0, as in H04); One never shells out to `git` in the control plane.
12. **SSH host keys are pinned.** First contact stores the host key fingerprint and shows it; the user may paste the
    expected fingerprint before the first contact; a changed key refuses every fetch until a person with
    `sources:manage` accepts the new key (audited). The published fingerprints of github.com, gitlab.com,
    bitbucket.org and codeberg.org are built in.
13. **Deploy keys** are Ed25519, generated per binding by One (`ssh-key`, Apache-2.0/MIT), private part sealed on the
    connection, public part registered by API where the host allows it (GitLab, Gitea/Forgejo, Bitbucket) or shown to
    copy. Keys are never sent to a browser; deleting the binding removes the key from the host when it was added by API.

### 3.3 Selection, refs and checkout

14. **Picking**: connection → repository (search) → branch or tag → path, with a tree browser over `list_tree`
    (cached 60 s). The "scan" button asks H11's detector (`POST /v1/builds/detect`) to read the tree and at most 200
    files ≤ 256 KiB each, and fills strategy, ports and Dockerfile/Compose paths.
15. **Refs**: `branch` (auto-deploys on push), `tag` with a glob (`v*`, auto-deploys on tag), or `commit` (a pinned
    SHA: auto-deploy is off). Every ref passes the existing `git check-ref-format` subset of `PreviewRef::parse`.
    Manual and API deploys (H10) may name any commit reachable from the bound repository.
16. **Clone options**: `depth` (default 1; 0 = full history), `submodules` (`none` default | `recursive`; on GitHub the
    clone token is narrowed to the repository plus the submodule repositories `.gitmodules` names at that commit
    within the same installation, so private submodules work; submodules on other hosts need their own deploy key), `lfs` (default false),
    `keep_git_dir` (default false: `.git` is removed from the build context). These are part of H11's build
    fingerprint.
17. **Checkout leases**: H11's build program asks `sources` for a `CheckoutSpec { url, ref, commit, depth,
    submodules, lfs, credential lease }`. The credential is minted per build (`clone_credential`, TTL ≤ 60 min,
    one repository, read-only), sent to the builder just in time over the agent link (H04 decision 12: memory or
    tmpfs only), and never stored in `p_builds`, logs or events.
18. **Overlays** (`source.overlays[]`): `{ path, op: create|replace|delete, file: var_… (an H09 file variable) |
    content (≤ 64 KiB) }`, applied on the builder after checkout and before the build. Paths are relative to
    `root_dir`; absolute paths, `..` and paths through symlinks are refused. Their content hash joins the build
    fingerprint and the release's `source` (H01), so a rollback restores them. Overlays replace "fork it to change one
    file".

### 3.4 Events and triggers

19. **Normalised events**, appended to the outbox by the provider in the webhook's transaction after verification
    and delivery dedupe (the existing `deliveries` pattern; 7-day retention): `vcs.push` (unchanged payload, branches
    only, existing consumers untouched), `vcs.tag` (the same `Push` payload for `refs/tags/*`), `vcs.pull_request
    { host, owner, repo, repo_external_id, number, action: opened|updated|reopened|closed|merged|labeled|unlabeled|commented
    (only for a comment whose whole body is a `/ever …` command, with the commenter's login; H12), head_sha, head_ref, head_repo, base_ref, from_fork, author_login, author_association, labels[], draft, delivery,
    workspace }`, `vcs.package_published { host, owner, package, tag, digest }`.
20. **Routing** (`sources.route`, a durable consumer): for each `vcs.push`/`vcs.tag`, find bindings by host + repo id
    + ref match; drop when the head commit message carries a skip marker (`[skip deploy]`, `[deploy skip]`,
    `[skip cd]`, `[skip ci]`, `[ever skip]`; they apply to branch pushes, tags and pull-request updates (H12); per binding
    `skip_markers: false` turns this off; manual deploys ignore markers); evaluate `watch_paths` (gitignore-style globs
    with `!` negation, `globset` MIT; default `[root_dir/**]`, everything when both are empty; `auto` adds the local
    packages the root depends on, read by H11's detector from pnpm/npm/yarn workspaces, Cargo workspace members and Go
    `replace` directives) against the union of changed files; when the payload's list is missing or capped,
    call `watch_compare`; when that is unavailable, treat as changed. A match appends `source.changed { resource_id,
    environment_id, ref, commit, previous, trigger: push|tag, matched_paths (≤ 20), changed_paths }` and advances
    `last_seen_sha` in one transaction (`changed_paths`, for the workflow triggers of H61: every path the push changed
    when the payload's uncapped list or the compare gave it, at most 100 paths and 32 KiB, else `null`). Branch deletion
    (all-zero head) appends `source.ref_deleted`. H10 consumes `source.changed`; H12 consumes `source.ref_deleted` and
    `source.pull_request`.
21. **Polling and generic webhooks.** Bindings on `vcs-git`, and any binding whose host webhooks have failed for 30
    minutes, are polled (`sources.git_poll` every 30 s picks due rows; default interval 2 min, 1–60 allowed). Generic
    webhooks: `POST /v1/hooks/git/{hook}` with `X-Ever-Token` or `X-Ever-Signature-256: sha256=<hmac>`; the body is
    never trusted for the commit: a valid call only makes the binding due for an immediate poll. 20 failed
    verifications per hook in 10 minutes answer `429` for 15 minutes and emit a security event. For `vcs-git` the
    commit's file list is not known in the control plane, so watch paths are evaluated by H11's build program on a
    blobless fetch (a build with no watched change ends `skipped`).
22. **Pull requests** are forwarded, not acted on: `vcs.pull_request` → one `source.pull_request` per project that has
    bindings on the repository, carrying `from_fork` and `author_permission` (asked of the provider once per head SHA).
    H12 decides what a pull request does. Titles, branch names and labels are data only: nothing here interpolates
    them into a command, a build argument or a file name.

### 3.5 Images

23. **Image sources** name a registry connection (H11 `reg_…`, or none for public images), a repository, and either
    a pinned digest, a fixed tag, or `track { mode: tag | semver | regex, value }`: `tag` follows the digest of one
    tag (`latest`, `stable`), `semver` picks the highest tag satisfying a range (`semver` crate, MIT/Apache-2.0),
    `regex` the newest tag (by push time) matching a pattern evaluated in linear time (`regex`). A release always pins
    the resolved digest (H01 decision 14).
24. **Polling** (`sources.image_poll`, every minute over due rows; default interval 5 min, 1–60) uses manifest `HEAD`
    requests and tag lists through `ImageRegistries`; an image index is followed by its index digest, and untagged
    per-platform manifests are ignored. **Webhooks** shorten the wait: `vcs.package_published` from the GitHub App,
    and `POST /v1/hooks/registry/{hook}` for registries that can only call a plain URL (a 256-bit token in the path,
    stored as SHA-256: the one hook kind with a token in the URL, because those senders cannot add a header or a
    signature, and safe because a call only makes the watch due; the registry stays the source of truth). A change appends
    `source.image_updated { resource_id, tag, digest, previous_digest }` once per digest.
25. **Network rules** for every user-supplied host (Git URLs, registries, webhooks we call): on the hosted
    installation `outbound::public` applies (https or ssh only, public addresses only, no redirects, bounded time
    and size); a self-host may allow private addresses with `ONE_SOURCES_ALLOW_PRIVATE=1`. Builders on BYO nodes reach
    private hosts directly, since the clone runs there.

### 3.6 Uploads and inline sources

26. **Uploads**: `POST /v1/sources/resources/{id}/uploads` (multipart up to 100 MiB) or a presigned `PUT` to storage
    (exists: `sigv4` presign) up to 500 MiB. Accepted: `.zip`, `.tar`, `.tar.gz`, `.tar.zst`. A validation program
    (`sources.upload_validate`) refuses absolute paths, `..`, symlinks or hard links that resolve outside the root,
    device files, more than 100,000 entries, more than 2 GiB uncompressed, and any entry with a compression ratio above
    100:1; it strips a single top-level folder and stores a normalised `uploads/<workspace>/<upl>.tar.zst` with its
    SHA-256. `p_sources.uploads (id upl_…, workspace_id, resource_id, status receiving|validating|ready|refused|expired,
    size_bytes, sha256, entries, storage_key, refused_reason, created_by, created_at, expires_at)`. Uploads referenced
    by a retained build are kept; others expire after 7 days.
    For build checkout, issue a 15-minute read for one ready, attached, normalized object. Check workspace, resource,
    upload, size and digest before issue. Object storage signs a GET. A local store authenticates a sealed grant on
    `GET /v1/sources/checkout` and rechecks the binding. Carry the grant in a sensitive header. Neither a platform
    API key nor a persistent download credential belongs in the build. The executor checks the bytes before unpacking.
27. **`ever-one deploy --dir <path>`** packs the folder with `.gitignore`, `.everignore` and `.dockerignore` rules,
    always leaves out `.git/` and `.ever/`, omits `.env` and `.env.*` unless `--include-dotenv`, prints the file count and size, uploads,
    and asks H10 to deploy. It is the "deploy without a Git host" path for any resource kind with a build.
28. **Inline sources** keep a Dockerfile (built with an empty context or with `inline.files[]`, each ≤ 64 KiB) or a
    Compose document (imported to a `stack` by H05 decision 17 and re-imported when edited). They are versioned with
    the resource spec (H01 generations).

### 3.7 Surfaces (constitution IX)

29. **Actions:** `sources.connect`, `sources.disconnect`, `sources.repos`, `sources.branches`, `sources.tags`,
    `sources.tree`, `sources.accept_host_key`, `sources.deploy_key_create`, `sources.hook_create`,
    `sources.hook_rotate`, `sources.upload`, `sources.check` (binding health: last delivery, last commit, webhook state,
    poll state). Each is REST (OpenAPI), CLI, MCP and console. **Permissions:** `sources:read`, `sources:write`
    (bind, upload, hooks), `sources:manage` (connections, host keys, deploy keys). Members without access get 404.
    **Topic** `sources` (workspace-scoped), allow-listed fields `resource_id, kind, ref, commit_short, health, at`
    (never commit messages, file paths or URLs with credentials).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/vcs` | T1 | `SourceCx`, credential kinds, the methods of decision 6 (defaults), events of decision 19, `vcs-conformance` kit |
| `crates/contracts/resources` | T1 | `schema/source.schema.json` (decision 2), referenced by the `app`, `static`, `stack` kind schemas |
| `crates/plugins/sources` | T4 | new: `p_sources`, connections, bindings mirror, routing consumer, polls, image watches, uploads, hooks, leases, actions |
| `crates/plugins/vcs-github` | T4 | tags, pull requests, packages, per-repo clone tokens, several installations, workspace Apps (manifest flow) |
| `crates/plugins/vcs-gitlab` | T4 | tag + MR hook events, project deploy tokens, `internal_url` |
| `crates/plugins/vcs-bitbucket`, `vcs-gitea`, `vcs-git` | T4 | new providers |
| `crates/plugins/vcs-fake` | T4 | every new method and event, fault injection (signature, truncated payloads, renames) |
| `crates/server` | T5 | `ever-one sources …`, `ever-one deploy --dir` (packer) |
| `packages/plugins/sources` | — | connections page, source picker (repo, ref, tree, scan), upload drop zone, image source form, binding health card |

## 5. Surfaces

REST: `GET|POST /v1/sources/connections`, `DELETE /v1/sources/connections/{id}`, `GET
/v1/sources/connections/{id}/{repos|branches|tags|tree}`, `POST /v1/sources/connections/{id}/host-key`, `POST
/v1/sources/connections/{id}/deploy-keys`, `GET /v1/sources/resources/{id}`, `POST /v1/sources/resources/{id}/uploads`,
`POST /v1/sources/resources/{id}/hooks`; webhooks (root router, the platform's webhook exception to the plugin
prefix) `POST /v1/hooks/github[/<app>]`, `/v1/hooks/gitlab/<watch>` (exist), `/v1/hooks/bitbucket/<watch>`,
`/v1/hooks/gitea/<watch>`, `/v1/hooks/git/<hook>`, `/v1/hooks/registry/<hook>`.
CLI: `ever-one sources connect github|gitlab|bitbucket|gitea|git …`, `ever-one sources repos|branches|tags|tree`,
`ever-one sources keys create|list|delete`, `ever-one sources check <resource>`, `ever-one deploy --dir <path>
--resource <r>`. MCP tools for every action. Console: Connections page; the Source tab of a resource.

## 6. Acceptance criteria

- **A-H08-1** Every existing VCS, projects and watch test passes unchanged; `vcs.push` keeps its payload and is never
  emitted for a tag (a known-good control emits `vcs.tag` for the same delivery).
- **A-H08-2** `vcs-conformance` passes on `vcs-fake`, `vcs-gitea` (Gitea and Forgejo containers) and `vcs-git`
  (sshd + smart-HTTP containers) in CI, and on `vcs-github`, `vcs-gitlab`, `vcs-bitbucket` against recorded fixtures
  plus the live tier (skipped with a notice without credentials, rule R144).
- **A-H08-3** Each provider refuses a bad or missing signature (no event, no delivery row) and acknowledges a
  redelivery once; a correctly signed delivery is the control.
- **A-H08-4** Watch paths: property test over random trees and globs; a truncated payload uses compare; compare
  unavailable → changed; a skip marker suppresses an automatic trigger and not a manual one.
- **A-H08-5** A binding through another workspace's connection is impossible (API and action layer); linking an
  installation the person's token cannot list is refused, with a listed installation as control.
- **A-H08-6** Clone credentials are one repository, read-only, ≤ 60 minutes (fake asserts scope and expiry) and never
  appear in `p_sources`, `p_builds`, logs, events or audit rows (planted-token scan with a deliberately leaked control).
- **A-H08-7** A changed SSH host key refuses fetch and polling until accepted; built-in pins hold for the four hosts.
- **A-H08-8** On hosted settings, Git, registry and webhook URLs that resolve to private, loopback or link-local
  addresses are refused; with `ONE_SOURCES_ALLOW_PRIVATE=1` the same URL works (control).
- **A-H08-9** The malicious-archive set (traversal, absolute path, escaping symlink, device file, 100,001 entries,
  2 GiB + 1 byte, 1000:1 entry) is refused with a named reason; a well-formed archive with one root folder is accepted
  and stripped.
- **A-H08-10** Image tracking: semver picks the highest match, a moved tag triggers exactly once per digest, untagged
  platform manifests never trigger, and polls are `HEAD` requests only (fake request log).
- **A-H08-11** Generic webhooks: a forged body commit is ignored (the remote head decides); the 21st failure in 10
  minutes answers 429.
- **A-H08-12** Pull-request events from GitHub, GitLab, Bitbucket and Gitea fixtures normalise to the same payload,
  with `from_fork` correct for same-repository and fork fixtures.
- **A-H08-13** A repository rename or transfer keeps its bindings (id-based match); revoked access sets
  `unavailable` and pauses triggers.
- **A-H08-14** Overlays apply and change the build fingerprint; `..`, absolute and symlinked paths are refused.
- **A-H08-15** Every action is reachable from REST, CLI and MCP (the surface-parity test covers the new actions).
- **A-H08-16** A public repository given by URL (connection credential `none`) lists branches and its tree, and the
  scan (H11 detector fake) fills strategy and ports before any build; a private repository without a credential is
  refused naming the fix.
- **A-H08-17** A `tag` binding with glob `v*` triggers on `v1.2.0` and not on `release-1` or a branch push; a `commit`
  binding never triggers automatically while a manual deploy of a reachable commit works (control).
- **A-H08-18** Clone options reach the checkout spec and the build fingerprint: `submodules: recursive` clones a
  private submodule of the same installation with the narrowed token and refuses one outside it, naming it; `lfs`
  fetches pointer files; `.git` is absent from the context unless `keep_git_dir`.

## 8. Not in this spec

What a change does (deploy, queue, rollback: H10); building (H11); pull-request previews, comments and commit
statuses (H12); per-member access to connections (H23); Azure DevOps, AWS CodeCommit and Bitbucket Data Center as
API providers (later; `vcs-git` clones and polls them); GitHub Actions runners (H33); Zero data-repo watches (unchanged;
H21 maps Zero sites).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H08-1 | GitHub App permissions for hosting | §7 list: `contents: write` and `pull_requests: write` from the start (H07 GitOps pull requests), commit statuses write for H12; tokens narrowed per use. |
| Q-H08-2 | Generic-Git polling interval | 2 minutes, 1–60 per binding. |
| Q-H08-3 | Private-network Git hosts and registries on the hosted installation | Refused; self-hosts opt in; BYO builders clone private hosts themselves. |
| Q-H08-4 | Upload limits | 500 MiB compressed, 2 GiB uncompressed, 100,000 entries. |
| Q-H08-5 | `.env` files in `ever-one deploy --dir` | Included only with `--include-dotenv`. |
| Q-H08-6 | Per-workspace GitHub Apps | Allowed (P2); the instance App stays the default. |
| Q-H08-7 | `[skip ci]` as a deploy skip marker | Honoured, and switchable per binding. |
| Q-H08-8 | A token in the URL of registry webhooks (their senders cannot sign) | Accepted only there, because the call carries no trusted data; every other hook is header- or HMAC-authenticated. |

## 10. Constitution check

I (a plugin; providers behind the existing `vcs` contract with `vcs-fake`; registries through H11's contract) ✓ ·
II (`russh`, `ssh-key`, `globset`, `semver`, `zip`, `tar`, `zstd` crates: MIT/Apache-2.0/BSD) ✓ · III (sources are
addresses; uploads are the user's own archive and exportable; nothing is captured that the user cannot take away) ✓ ·
IV (binding health and source events live, allow-listed) ✓ · V (routing is an indexed lookup per event) ✓ · VI ✓ ·
VII (conformance kit, fixtures, controls for every refusal) ✓ · VIII (no new required service; generic Git needs no
Git host plugin) ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓. Vendor-neutral copy: host names appear only in each provider's UI.
