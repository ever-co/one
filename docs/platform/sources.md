---
title: "Sources"
description: "Where a resource's code comes from: workspace connections to Git hosts, repository bindings, and what a push, a tag or a skip marker does."
sidebar_position: 12
---

A resource that builds (an `app` today) names its **source** in its spec: where its code or image comes from. A source is exactly one of:

| `source.kind` | What it is | Status |
|---------------|------------|--------|
| `git` | a repository on a Git host, at a branch, a tag glob or a pinned commit | routed today: pushes and tags trigger, see below |
| `image` | an image repository with a pinned digest, a fixed tag, or tracking (`tag`, `semver`, `regex`) | a tracked image in one of the workspace's registries is watched (see [Image sources](#image-sources)) |
| `upload` | an uploaded archive (`upl_…`), see [Uploads](#uploads) | validated, kept, handed to builds |
| `inline` | a Dockerfile (with up to 32 small files) or a Compose document, each at most 64 KiB, see [Inline sources](#inline-sources) | checked, handed to builds |
| `none` | nothing to build: the kind owns its image | |

```json
{
  "source": {
    "kind": "git",
    "connection": "con_01JC…",
    "repo": "acme/shop",
    "ref": { "branch": "main" },
    "root_dir": "apps/web",
    "watch_paths": ["apps/web/**", "packages/ui/**", "!**/*.md"]
  }
}
```

The whole block is checked against [`source.schema.json`](https://github.com/ever-co/one/blob/develop/crates/contracts/resources/schema/source.schema.json) when the resource is created or changed, and the connection must belong to the resource's own workspace.

## Connections

A **connection** (`con_…`) links your workspace to a Git host. Each connection belongs to one workspace and serves only it: a resource of another workspace can never name it.

| Kind | What it is | The proof the host must give |
|------|------------|------------------------------|
| `installation` | an app installation on an organisation or user (GitHub) | **your own** account on the host lists that installation |
| `token` | an access token (personal, project, group or workspace) | the token signs in and sees at least one repository |
| `basic` | a user name and a password or token | as for a token |
| `ssh_key` | a key the platform generates for a Git server reached over SSH | the server presents a host key, pinned on first contact (see [Any Git server](#any-git-server)) |
| `oauth_app` | your workspace's OAuth application on a Gitea or Forgejo instance | a person authorizes it on the instance; the grant then signs in and sees at least one repository (see [Gitea, Forgejo and Codeberg](#gitea-forgejo-and-codeberg)) |
| `none` | public repositories only | none |

The credential is sealed with the platform's key ring (bound to the connection's row), never shown again by any screen, API or CLI, and erased when you unlink the connection. A connection that a resource source still uses cannot be unlinked (`409`, reason `connection-in-use`). When the host refuses to renew a stored credential, the connection shows `needs_reconnect`; a call the host refuses answers `409` with reason `needs-reconnect`.

Linking an installation needs your own account connected to the host first (your personal Git connection, the one the console asks for when you create a Zero project). Linking the same installation twice in one workspace is refused (`409`, reason `already-linked`).

## Refs

| `ref` | Deploys automatically on | `auto` |
|-------|--------------------------|--------|
| `{ "branch": "main" }` | a push to the branch | `push` (default) or `off` |
| `{ "tag": "v*" }` | a tag whose name matches the glob (`*`, `?`) | `tag` (default) or `off` |
| `{ "commit": "<40 hex>" }` | never: a pinned commit only deploys when you ask | `off` |

Branch names and tag globs follow Git's rules for ref names (no `..`, no leading `-`, no spaces). A manual or API deploy may name any commit the bound repository has, whatever the ref.

## What a push does

For every resource bound to the repository (matched by the host's stable repository id, so a renamed or transferred repository keeps its bindings):

1. **The ref must match**: the bound branch, or a tag matching the bound glob. A pinned commit never triggers. A push the resource has already seen (a host's redelivery) changes nothing.
2. **Skip markers.** A head commit whose message contains `[skip deploy]`, `[deploy skip]`, `[skip cd]`, `[skip ci]` or `[ever skip]` does not trigger (set `"skip_markers": false` to turn this off). Manual deploys ignore markers.
3. **Watch paths** decide in a monorepo. They are gitignore-style globs: `*` stays inside a directory, `**` crosses directories, a pattern without `/` matches at any depth, a leading `/` anchors at the repository root, a pattern naming a directory covers everything in it, and `!` excludes. The last matching pattern wins. Without patterns, the watch is `root_dir/**`; without a root directory either, every path. When the host's payload lists no files or says its list is cut short, the platform asks the host to compare the commits; when the comparison is unavailable, the push counts as changing everything.
4. **A match** records the commit and appends `source.changed` (resource, environment, ref, commit, the previous commit seen, the first 20 matched paths). A deleted branch appends `source.ref_deleted`.

Deploying on `source.changed` is the job of releases and deployments; this page covers the trigger.

When the connection can no longer read the repository (access removed, repository gone), the binding's health becomes `unavailable` and its triggers pause; `source.unavailable` is appended. **Check now** (`sources.check`) asks the host again and clears it when the repository is back.

An app installation that changes does the same without waiting for a push: removing a repository from the installation pauses the resources bound to it, suspending or deleting the installation pauses every resource bound through it (a deleted one marks the connection `revoked`), and adding the repository back or lifting the suspension resumes them. A repository that is only renamed or transferred keeps its bindings.

## Webhooks and clone credentials

Binding a resource sets two things up on the repository, through the resource's connection. Both belong to the pair (connection, repository): every resource bound to that repository through that connection shares them, and they are removed from the host when the last such resource is unbound. The set-up runs as an operation you can follow on the **Operations** page (`sources.hook_install`, and `sources.hook_remove` for the removal).

**How new commits arrive** (`delivery` in a resource's source check):

| `delivery` | Meaning |
|------------|---------|
| `app` | the host's app installation delivers pushes by itself (GitHub installations); nothing is installed |
| `webhook` | the platform installed a webhook on the repository, with a secret it generated and keeps sealed; a delivery that does not present that secret is refused and counted |
| `poll` | no webhook: the host has none to install, or it refused (`delivery_reason` says why, for example that the token lacks Maintainer access). The platform asks the host for the bound ref's head every two minutes (`poll_interval_minutes` on the source, 1 to 60) |
| `pending` | not set up yet |

A webhook that has not verified a delivery for 30 minutes hands its resources to the poller (health `webhook_failing`) until a delivery verifies again. A polled head is routed exactly as a push: the same ref matching, skip markers, watch paths and `source.changed`. A host that knows only Git's own protocol tells neither file lists nor commit messages, so every moved head triggers there and the build evaluates the watch paths.

### A webhook for any Git server

A Git server with no API to install a hook through can still tell the platform about a push. Create the resource's **generic webhook** (`sources.hook_create`): you get a URL (`/v1/hooks/git/<hook>`) and a secret, shown once. Have the server call the URL after a push with the secret as `X-Ever-Token`, or with `X-Ever-Signature-256: sha256=<HMAC-SHA256 of the body with the secret>`.

The body is never trusted: a valid call only makes the platform look at the repository now, and the repository's own head decides what changed. Twenty calls that do not verify within ten minutes block the hook for fifteen (every call then answers `429`, a valid one included); the block is audited. Rotating the secret (`sources.hook_rotate`) replaces it and lifts a block. The hook goes away with the resource's Git source.

**What clones authenticate with** (`clone` in the check): where the host can issue a credential for that one repository, the platform asks for one, seals it, and uses it for every checkout (`narrowed: true`). Where the host cannot, or refuses, clones use the connection's own credential and the check says so (`narrowed: false`, with the reason in `warning`): the lease still names one repository and ends within the hour, but the credential itself is as wide as you made it.

## Pull requests

A pull or merge request on a bound repository is forwarded, not acted on: for each project with bindings on the repository the platform appends one `source.pull_request` (number, action, head commit and branch, base branch, whether the head is in a fork, the author and **the author's permission in the repository**, labels, draft), once per delivery. The permission is asked of the host once per head commit and author, through the project's own connection. What a pull request does (a preview, a comment) is the job of preview environments. Titles, branch names and labels are data only: nothing interpolates them into a command or a file name.

## Checkouts

A build checks a resource's source out through a **lease**: the bound ref's head (or a commit the repository has, for a manual or API deploy), the resource's clone options (`depth`, default 1, 0 for the full history; `submodules`, `none` or `recursive`; `lfs`; `keep_git_dir`), its `root_dir`, and a clone credential minted for that one checkout: **one repository, read-only, valid at most 60 minutes**. The credential goes to the builder and nowhere else: no table, event, log or audit entry holds it. A binding whose repository is unavailable refuses checkouts (`source-unavailable`).

With `"submodules": "recursive"` the lease also opens the **private submodules that `.gitmodules` names at that commit and that live in the same connection** (relative URLs and URLs of the same host). A submodule the connection cannot see refuses the checkout by name (`submodule-outside-connection`) before any credential is minted. Public submodules need no credential. Submodules on another host, and submodules of submodules, are not covered by the lease: give them their own connection, or make them public.

## Overlays

A Git source can change files after checkout without a fork: `overlays` is a list (at most 64) applied in order, each `{ "path", "op", "content" | "file" }`:

```json
"overlays": [
  { "path": "config/app.toml", "op": "replace", "content": "port = 8080\n" },
  { "path": "certs/ca.pem", "op": "create", "file": "var_01JC…" },
  { "path": "docs/README.md", "op": "delete" }
]
```

| `op` | Does | Refused when |
|------|------|--------------|
| `create` | adds a file (and the folders it needs) | the file exists |
| `replace` | replaces a file | the file does not exist, or is a folder |
| `delete` | removes a file | the file does not exist, or is a folder |

`content` is inline (at most 64 KiB); `file` names a [file variable](variables.md) whose content the build reads. Paths are relative to the source's `root_dir`. An absolute path, `..`, a path inside `.git`, and a path named twice are refused when the resource is saved; a path through or onto a symlink (even one the repository holds) is refused when the build applies it. The overlays' content hash is part of the build's fingerprint, so changing one rebuilds, and a release records it, so a rollback brings the old files back.

## Uploads

A resource can build from an archive you send instead of a Git repository: a `.zip`, `.tar`, `.tar.gz` or `.tar.zst` (told apart by their content, not their name).

1. **Send it.** `POST /v1/sources/resources/{id}/uploads` with the archive as the body (raw bytes, or a form whose `archive` field holds it) takes up to 100 MiB at once. For a larger archive (up to 500 MiB), the same `POST` with JSON `{ "size_bytes": n }` (`sources.upload`) answers where to `PUT` exactly that many bytes: a presigned address of the platform's object store, then `POST /v1/sources/uploads/{upl}/complete`; an installation that stores files on its own disk takes them through `PUT /v1/sources/uploads/{upl}/content` up to 100 MiB.
2. **It is checked** (`sources.upload_validate`, an operation on the **Operations** page). The archive is refused, with the reason named, when an entry has an absolute path or `..`, a symlink or hard link points outside it, a path goes through a symlink, an entry is a device file or a pipe, an entry is named twice, it holds more than 100,000 entries or more than 2 GiB of files (counted as read, never as declared), or an entry of 1 MiB or more expands more than 100:1. A single top-level folder is removed (`stripped` names it), macOS's `__MACOSX/` folders are dropped, owners are cleared and modes become `0644` or `0755`. The result is kept as `.tar.zst` with its SHA-256; the archive as sent is deleted either way.
3. **Use it.** Once `ready`, set the resource's source to `{ "kind": "upload", "upload_id": "upl_…" }`. A refused or expired upload cannot be a source.

An upload that no resource names expires after 7 days; one a resource names is kept. `GET /v1/sources/uploads/{upl}` shows its status (`receiving`, `validating`, `ready`, `refused` with `refused_reason`, `expired`), size, entries and SHA-256.

### `ever-one deploy --dir`

```bash
ever-one deploy --dir . --resource res_01JC…
```

first prints what the platform's detector makes of the folder, read the way a repository is read: what it found (the kind, framework and language), the directory, the install, build and start commands, the port, what it wants attached (a database), the variables it names, how much it read (`read       N files, B bytes`, and `(the listing was cut)` when the folder has more entries than a listing holds), and its findings. The read has a budget (40 files, 2 MiB, 256 KiB a file, 10 seconds): a file larger than a read allows is never read, in part or whole, and is named on a `skipped` line (a root manifest is also the finding `detect.manifest_unreadable`); symbolic links are never followed, and dependencies and build output are not listed. With `--json` the analysis is the document's `detection`. The detection only informs: the folder is packed whatever it says.

It then packs the folder, uploads it, waits for the check and makes the upload the resource's source (a new generation of its spec). The pack follows the folder's `.gitignore` files (nested ones too, and the repository's above it), `.everignore` and `.dockerignore`, and always leaves out `.git/`, `.env` and `.env.*` (`--include-dotenv` keeps the `.env` files). It prints the file count and sizes; `--dry-run` lists the files and uploads nothing. A resource that builds from a Git repository or an image keeps it unless you add `--replace-source`.

## Image sources

`{ "kind": "image", "repository": "grafana/grafana", "tag": "11.3.1" }` runs one tag, `"digest": "sha256:…"` one image. With `"track"` the resource follows the registry: `{ "mode": "tag", "value": "stable" }` follows one tag's image, `{ "mode": "semver", "value": "^11.2" }` the highest tag in the range (a leading `v` is read too), `{ "mode": "regex", "value": "^release-\d+$" }` the greatest matching tag. A tracked image names the workspace registry it lives in (`"registry": "reg_…"`, see the registry page); every `interval_minutes` (default 5, 1 to 60) the platform reads the registry's tags and resolves the chosen one (an index by its index digest). The first look records the digest; every new one after it appends `source.image_updated { resource_id, tag, digest, previous_digest }` once, which a release follows. `sources.check` shows the tag and digest seen, the next look, and the last error.

To skip the wait: GitHub's published packages (through the platform App) make the watch of that image due, and `POST /v1/sources/resources/{id}/image-hook` (`sources.image_hook_create`, `sources:write`) answers a URL with a fresh token for a registry that can only call a plain address; a call to it only makes the watch due, the registry stays the source of truth. A public image without a registry is run as named; tracking one waits for the platform's public registry reader.

## Inline sources

`{ "kind": "inline", "dockerfile": "FROM …" }` builds a Dockerfile with an empty context, or with `files` (at most 32, each at most 64 KiB, paths inside the context, each named once). `{ "kind": "inline", "compose": "services: …" }` keeps a Compose document: one YAML document whose `services` mapping names at least one service, each with an `image` or a `build` (anchors and `<<` merges are fine, under the limits a stack's Compose file is built under: at most 256 KiB, 128 levels, 50,000 nodes and 4 MiB of text once its tags are spelled out, and aliases that add at most ten times what the document writes once copied, at least 50,000 nodes and 1 MiB and never more than 100,000 nodes or 16 MiB, a tag's text counting as text; the check counts what the aliases add before anything is built). The check refuses a document past one of those limits. A document within them is then read by the Compose reader that deploys the stack, and the check refuses what that reader refuses, such as a key written twice in one mapping, an alias inside the value its own anchor names, a wrong core tag (`!!int x`), an integer past 64 bits, a key that is not text, a merge (`<<`) of something that is not a mapping, or a local tag other than Compose's own `!override` and `!reset`, which read as Compose reads them, or a `!reset` key in a mapping that merges (`<<`), whatever the merge holds, or written again in its mapping. It also refuses a service that, once read, names no image and no build (one an alias or a merge gives only other keys, or whose `image` is reset), a service that uses `extends`, which the stack build does not read ("uses `extends`, which is not read: write the service out"), and a document left with no service. A service reset with any value (`!reset null`, `!reset []`) is left out, as the reader leaves it out. Both are saved with the resource's spec, so they are versioned with it.

## In the console

**Team settings → Git connections** lists the team's connections: name and id, host (and address for a self-managed one), how it reads (app installation, access token, user and password, an SSH key Ever One made, your OAuth application, or public repositories only), as whom and through which of your Apps, its status (Connected, Waiting for authorization, Needs reconnecting, Host key changed, Revoked), and when it was added. An SSH key connection shows its public key to add to the server as a read-only deploy key. **Connect a Git host** asks for the host (GitHub, GitLab, Bitbucket Cloud, Gitea, Forgejo or Codeberg, or any Git server), how Ever One proves it may read, the secret for that (stored sealed, never shown again), an address for a self-managed server (an SSH address for an SSH key), an optional host key, for a GitHub installation the App it belongs to, and an optional name; a refusal from the host stays in the form with its reason. Connecting an OAuth application sends you to the instance to authorize it; **Authorize** does it again later. **Accept host key** asks for the fingerprint you checked with the server's administrator. **Disconnect** asks for the connection's name. **Browse a connection** lists what a connection can read: search a repository, pick a branch.

**Your own GitHub Apps** lists the team's Apps (who owns each, on which GitHub, ready or not created yet) with **Install** for a ready one. **Register an App** asks for an optional name, organization and GitHub Enterprise Server, then takes you to GitHub to create it; GitHub sends you back to this page. **Forget** asks for the App's name.

A resource that can build from a source (an app or a job) has a **Source** tab on its page. Without a Git source it asks where the code comes from: **a Git repository** (the same picker: connection, repository, branch, and a directory for a repository with several apps, which **Browse** shows as a tree with the build files each directory holds), **an uploaded folder** (drop or choose a .zip, .tar, .tar.gz or .tar.zst archive up to 500 MiB; the platform checks it, then the resource builds from it), or **a container image** (a tag, a digest, or the newest tag matching a version range, one moving tag or a pattern), and sets the resource's `source` block. With one it shows the binding's health (Healthy, Webhook failing, Repository unavailable, Paused, with the reason), the repository, the branch it follows, the connection and its status, the head of the branch, the last commit seen, how new commits arrive (the host's app, a webhook, or polling), the webhook's state, what deploys automatically, and a warning when clones are not narrowed to the one repository. **Check now** asks the host again; **Change the repository or branch** opens the picker. With access to builds, **What the repository is → Scan** reads the repository at its newest commit (as you, changing nothing) and shows what a build would make of it: the directory, language and versions, framework, package manager, how it is built, the install, build and start commands, the port, what it wants attached, the variables it needs that nothing provides, what the scan found (blockers first), and the Dockerfile the `detect` strategy would write, or why none can be written yet (`POST /v1/builds/detect`, spec H11).

## In the API, CLI and assistant

Every operation is an action, reachable from the REST API, `ever-one` (with `ONE_URL` and an `ONE_API_KEY`), MCP and the assistant.

| Operation | REST | CLI |
|-----------|------|-----|
| list connections | `GET /v1/sources/connections` | `ever-one sources connections` |
| link | `POST /v1/sources/connections` `{ "host", "kind", "installation"?, "token"?, "user"?, "password"?, "label"? }` | `ONE_SOURCE_TOKEN=… ever-one sources connect gitlab --kind token` |
| unlink | `DELETE /v1/sources/connections/{id}` | `ever-one sources disconnect con_…` |
| accept a server's new SSH host key | `POST /v1/sources/connections/{id}/host-key` `{ "fingerprint" }` | `ever-one sources accept-host-key con_… --fingerprint SHA256:…` |
| the workspace's own Apps | `GET /v1/sources/apps` | `ever-one sources apps` |
| register an App of the workspace's own | `POST /v1/sources/apps` `{ "host", "name"?, "web_base"?, "organization"? }` | `ever-one sources app-register github` |
| forget an App | `DELETE /v1/sources/apps/{happ}` | `ever-one sources app-remove happ_…` |
| authorize an OAuth application (or again) | `POST /v1/sources/connections/{id}/authorize` `{ "redirect"? }` | `ever-one sources authorize con_…` |
| search repositories | `GET /v1/sources/connections/{id}/repos?query=` | `ever-one sources repos con_… --query shop` |
| branches | `GET /v1/sources/connections/{id}/branches?repo=acme/shop` | `ever-one sources branches con_… acme/shop` |
| tags | `GET /v1/sources/connections/{id}/tags?repo=acme/shop` | `ever-one sources tags con_… acme/shop` |
| files | `GET /v1/sources/connections/{id}/tree?repo=acme/shop&ref=main&path=apps` | `ever-one sources tree con_… acme/shop --ref main --path apps` |
| a resource's source and health | `GET /v1/sources/resources/{id}` | `ever-one sources check res_…` |
| create a resource's generic webhook | `POST /v1/sources/resources/{id}/hooks` | `ever-one sources hook-create res_…` |
| rotate its secret | `POST /v1/sources/resources/{id}/hooks/rotate` | `ever-one sources hook-rotate res_…` |
| upload an archive | `POST /v1/sources/resources/{id}/uploads` (the archive, or `{ "size_bytes" }`) | `ever-one deploy --dir <folder> --resource res_…` |
| a registry webhook URL for a tracked image | `POST /v1/sources/resources/{id}/image-hook` | `ever-one call sources.image_hook_create '{"resource":"res_…"}'` |
| say a presigned upload is in | `POST /v1/sources/uploads/{upl}/complete` | |
| an upload's status | `GET /v1/sources/uploads/{upl}` | `ever-one sources upload upl_…` |
| a resource's uploads | `GET /v1/sources/resources/{id}/uploads` | `ever-one sources uploads res_…` |

The CLI never takes a secret as an argument: a token, password or client secret comes from the environment variable you name (`--token-env`, default `ONE_SOURCE_TOKEN`; `--password-env`, default `ONE_SOURCE_PASSWORD`; `--client-secret-env`, default `ONE_SOURCE_CLIENT_SECRET`).

Permissions: `sources:read` (members and viewers: list, browse, check, see uploads), `sources:write` (members: hooks, uploads), `sources:manage` (admins and owners: link and unlink connections).

Changes are live on the workspace's `sources` topic: connection changes, binding health and `source.changed` show the resource, the ref and a short commit id, never file paths, commit messages or credentials; `upload.ready` and `upload.refused` show the upload, its resource and status.

## Git hosts

The hosts a platform can link are the Git host plugins it runs.

| | GitHub | GitLab |
|---|--------|--------|
| Connections | an app installation (proved by your own account), an access token, or none (public repositories) | an access token (personal, group or project) on the configured instance, or none (public projects) |
| Events | the app's webhook: branch pushes, tag pushes (as tags, never as branch pushes), pull requests, published container packages, installation changes | a project webhook installed through the connection (needs Maintainer): pushes, tag pushes, merge requests |
| Reads (repositories, branches, tags, files, commits, compare, pull requests, an author's permission) | an installation token narrowed to reading contents and metadata (and pull requests, for pull requests), or the connection's token | the connection's token |
| Clones | **an installation token minted for that one checkout, for the one repository (and the installation's private submodules when asked), reading contents only**, valid one hour at most. A token connection clones as itself (GitHub cannot narrow it) | **a project deploy token** (`read_repository`, that project only), created with the connection's token (needs Maintainer) and renewed before it expires. Without Maintainer, the connection's own token, with a warning |
| Private network | | `internal_url` on the connection is the address builders clone from, while the API is called on the public one |

### Your own GitHub App

The platform's GitHub App is the default. An organization that will not install it, or that runs GitHub Enterprise Server, can register **an App of the workspace's own** through GitHub's manifest flow (needs `sources:manage`):

1. `POST /v1/sources/apps` with `{ "host": "github" }`, plus `"organization": "<login>"` for an organization-owned App, `"web_base": "https://git.example.com"` for a GitHub Enterprise Server (its API is then `https://git.example.com/api/v3`) and an optional `"name"` (unique on GitHub, at most 34 characters). It answers `post_url` and `manifest`: a browser signed in to this workspace posts the manifest (as the form field `manifest`) to `post_url`; the console does this for you. You have ten minutes.
2. On GitHub, check the App and create it. GitHub sends you back to `/v1/sources/apps/callback`, which turns GitHub's one-time code into the App's identity and secrets, keeps the secrets sealed (client secret, webhook secret, private key) and lands on the Git connections page. Only the person who started the registration can complete it, once.
3. Install the App on the repositories it should see: `GET /v1/sources/apps` shows each App's `install_url` (never a secret).

The App asks for what the platform's App holds (contents and pull requests write, metadata and packages read, commit statuses write) and receives pushes, pull requests and published packages at `/v1/hooks/github/<happ_…>`, verified with **its own** webhook secret. Its events reach this workspace's sources only, and its installations are named `<happ_…>:<installation id>`, so a GitHub Enterprise Server's own numbering never meets github.com's. `DELETE /v1/sources/apps/{happ}` forgets the App and erases its secrets; its deliveries are refused from then on (delete the App on GitHub too). 

**Connections through your App.** Link an installation of your App like one of the platform App's, naming the App: `POST /v1/sources/connections` with `{ "host": "github", "kind": "installation", "installation": "<id>", "app": "happ_…" }` (CLI: `--kind installation --installation <id> --app happ_…`). The link is proved by your App itself (it sees the installation; no other workspace can name your App), and every read, clone and narrowed token goes through your App, on its own instance (a GitHub Enterprise Server's API and address). An App with linked connections cannot be removed (`409`, reason `connection-in-use`); unlink them first.

### Bitbucket Cloud

The provider `bitbucket` links a workspace, project or repository **access token** (`kind: token`; it needs read access to repositories and pull requests, and the webhook permission to install hooks), a user and an **app password** (`kind: basic`), or nothing for public repositories. A workspace access token, which has no member listing of its own, finds repositories through the workspaces it reaches. Repositories are kept by their UUID, so a renamed or moved repository keeps its bindings.

Binding a resource creates a repository webhook with a secret the platform generated (`repo:push` and the pull-request events); a delivery is accepted only with a valid `X-Hub-Signature: sha256=…` of its body. One push delivery can carry several ref changes: each becomes its own push or tag, once. Bitbucket lists no files in a push, so the platform compares the commits to evaluate watch paths. A pull request is forwarded with its head commit (Bitbucket names it by a short hash in the delivery), the fork flag and the author; Bitbucket has no simple call for an author's permission, so it is `unknown`. Clones use a **read-only access key** (deploy key) the platform makes and adds to the repository when the connection has admin rights on it: checkouts then clone over SSH from bitbucket.org, whose published host keys are built in, with that key alone (`clone.credential` is `deploy_key`, `clone.narrowed` is `true`). Without admin rights, clones use the connection's credential over HTTPS (`x-token-auth` with a token; `clone.narrowed` is `false`, with the reason).

Bitbucket Data Center is not this provider's: a connection naming another address than Bitbucket Cloud is refused (the generic Git provider clones and polls it).

### Gitea, Forgejo and Codeberg

One provider (`gitea`) serves the three. A connection names the instance (`base_url`, for example `https://codeberg.org`) and holds a personal access token, or nothing for public repositories. Repositories, branches, tags, files, commits, compare, pull requests and an author's permission are read with the token. Binding a resource creates a repository webhook with a secret the platform generated; a delivery is accepted only with a valid HMAC-SHA256 of its body (`X-Gitea-Signature` or `X-Forgejo-Signature`), once per delivery. Without admin rights on the repository the webhook is refused and the resource is polled. Clones use the connection's token (the host cannot narrow it, so `clone.narrowed` is `false`); `internal_url` is the address builders clone from.

**Deploy keys.** When the instance's SSH host key is known, binding a resource also adds a **read-only deploy key** the platform made to the repository (needs admin rights), and checkouts clone over SSH with that key alone (`clone.credential` is `deploy_key`, `clone.narrowed` is `true`); unbinding the last resource removes it. codeberg.org's published host keys are built in. For your own instance, give its host key when you link the connection: `host_key` with the full line as in `known_hosts` (`ssh-ed25519 AAAA…` or `ecdsa-sha2-nistp256 AAAA…`, from `ssh-keyscan` checked with the instance's administrator; a fingerprint alone is refused because builders need the key). Without it, or without admin rights, clones use the connection's token as above. A checkout that needs private submodules uses the connection's token, since a deploy key opens its one repository.

**With your OAuth application.** Instead of a token, a connection can hold an OAuth2 application your workspace registered on the instance (on Gitea and Forgejo: *Settings → Applications → OAuth2 applications*, a confidential client). Register this installation's callback as its redirect URI: `https://<your platform address>/v1/sources/oauth/callback` (`sources.authorize` answers it as `redirect_uri`). Then:

1. Link it: `POST /v1/sources/connections` with `{ "host": "gitea", "kind": "oauth_app", "base_url": "https://git.example.com", "client_id": "…", "client_secret": "…" }` (CLI: `ONE_SOURCE_CLIENT_SECRET=… ever-one sources connect gitea --kind oauth_app --base-url https://git.example.com --client-id …`). The connection is created with status `needs_reconnect`: until someone authorizes it, every read through it answers `409` with reason `needs-reconnect`.
2. Authorize it: `POST /v1/sources/connections/{id}/authorize` (`sources.authorize`, needs `sources:manage`) answers the instance's page (`url`, valid ten minutes). Open it in a browser signed in to this workspace and approve; the instance sends you back to the callback, which lands on the Git connections page. The platform asks for `write:repository` (webhooks are a repository's settings) and `read:user`, and uses PKCE. Only the person who started an authorization can complete it, once.

The grant is sealed like any credential. When its access token is about to lapse it is renewed with the refresh token as the connection is used. If the instance refuses to renew it (the grant was revoked, or the application deleted), the connection shows `needs_reconnect` again: authorize it again the same way. An OAuth application of the platform itself (one for codeberg.org that every workspace could use) is not offered yet.

### Any Git server

The provider `git` binds a repository on any server that speaks Git over HTTPS. A connection names the server (`base_url`, for example `https://git.example.com`) with no credential (public repositories), or a user and a token (`basic`); a resource's `repo` is the path under it (`team/app.git`). The platform reads the server's branches, tags and default branch from Git's own protocol and never runs `git` itself. There is no repository list, no file browser and no commit message on this host; new commits are found by polling or the generic webhook above. A private repository without a credential is refused with `needs-credential`.

**Over SSH.** Link the server with `kind: ssh_key` and its SSH address as `base_url` (`ssh://git@git.example.com:2222`, or `git@git.example.com:path`). The platform generates an Ed25519 key for the connection, keeps its private half sealed, and answers its public half (`public_key`, also in the connection list): add it to the repository (or the server) as a read-only deploy key. A repository the key cannot read is refused with `needs-credential`; clones use the same key.

The server's **host key is pinned**: linking takes it on first contact and shows its fingerprint (`host_key_fingerprint`), or you can give the one you checked with the server's administrator beforehand (`host_key`, as `SHA256:…`); for github.com, gitlab.com, bitbucket.org and codeberg.org the keys they publish are built in. If the server later presents another key, every read and poll through the connection is refused (`host-key-changed`) and the connection's status says so, until someone with `sources:manage` checks the new fingerprint and accepts it: `POST /v1/sources/connections/{id}/host-key` with `{ "fingerprint": "SHA256:…" }` (`sources.accept_host_key`, audited). Builders get the pinned key as `known_hosts`, so they check the same server.

### Addresses you supply

An instance or server address must be `https` (or SSH, for a Git server) and resolve to a public address; redirects are not followed, and answers are bounded in time and size. An address that is, or resolves to, a private, loopback or link-local address is refused (`network-refused`). The operator of a self-hosted installation can allow private addresses with `ONE_SOURCES_ALLOW_PRIVATE=1`; an installation that itself answers on a loopback address (development) allows them too. A link-local or cloud metadata address stays refused even then, over HTTPS and over SSH.

A workspace may link several installations of the same host (one per organisation or user): each is its own connection. On GitLab a merge request's author is known from a webhook only when the author is the one acting; otherwise it is empty, and whoever decides on trust treats an unknown author as untrusted.
