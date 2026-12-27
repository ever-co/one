# Plan H08: sources

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model (`p_sources`, migrations owned by the `sources` plugin)

```sql
CREATE TABLE p_sources.connections (
  id TEXT PRIMARY KEY,                       -- con_<ulid>
  workspace_id TEXT NOT NULL,
  host TEXT NOT NULL CHECK (host IN ('github','gitlab','bitbucket','gitea','git','fake')),
  kind TEXT NOT NULL CHECK (kind IN ('installation','token','basic','ssh_key','oauth_app','none')),
  label TEXT NOT NULL, external_ref TEXT,   -- installation id, GitLab group, Bitbucket workspace, instance URL
  base_url TEXT, internal_url TEXT,
  credential_sealed TEXT,                    -- Sealer, AAD = "sources:connection:<id>"
  host_key_fingerprint TEXT, host_key_pinned_at TIMESTAMPTZ,
  status TEXT NOT NULL DEFAULT 'ok' CHECK (status IN ('ok','needs_reconnect','host_key_changed','revoked')),
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX connections_ref ON p_sources.connections (workspace_id, host, external_ref)
  WHERE deleted_at IS NULL AND external_ref IS NOT NULL;

CREATE TABLE p_sources.bindings (            -- mirror of resource specs' `source.kind = git`
  resource_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  environment_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '',   -- H12 per-ref instances
  connection_id TEXT NOT NULL REFERENCES p_sources.connections(id),
  host TEXT NOT NULL, repo_owner TEXT NOT NULL, repo_name TEXT NOT NULL, repo_external_id TEXT,
  ref_kind TEXT NOT NULL CHECK (ref_kind IN ('branch','tag','commit')), ref_value TEXT NOT NULL,
  root_dir TEXT NOT NULL DEFAULT '', watch_paths TEXT[] NOT NULL DEFAULT '{}',
  skip_markers BOOLEAN NOT NULL DEFAULT true, auto TEXT NOT NULL DEFAULT 'push' CHECK (auto IN ('push','tag','off')),
  last_seen_sha TEXT, poll_interval_s INT, next_poll_at TIMESTAMPTZ,
  health TEXT NOT NULL DEFAULT 'ok' CHECK (health IN ('ok','webhook_failing','unavailable','paused')),
  generation BIGINT NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX bindings_repo ON p_sources.bindings (host, repo_external_id);
CREATE INDEX bindings_repo_name ON p_sources.bindings (host, lower(repo_owner), lower(repo_name));
CREATE INDEX bindings_poll ON p_sources.bindings (next_poll_at) WHERE next_poll_at IS NOT NULL;

CREATE TABLE p_sources.hooks (               -- generic webhooks, registry webhooks, Bitbucket/Gitea watches
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('git','registry','bitbucket','gitea')),
  resource_id TEXT, connection_id TEXT, token_hash TEXT, secret_sealed TEXT, external_hook_id TEXT,
  failures INT NOT NULL DEFAULT 0, failures_since TIMESTAMPTZ, blocked_until TIMESTAMPTZ,
  last_delivery_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_sources.deliveries (delivery_id TEXT PRIMARY KEY, hook_id TEXT, received_at TIMESTAMPTZ NOT NULL DEFAULT now());

CREATE TABLE p_sources.image_watches (
  resource_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, registry_id TEXT, repository TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('pinned','tag','semver','regex')), value TEXT NOT NULL,
  current_tag TEXT, current_digest TEXT, interval_s INT NOT NULL DEFAULT 300,
  next_check_at TIMESTAMPTZ NOT NULL DEFAULT now(), failures INT NOT NULL DEFAULT 0, last_error TEXT
);

CREATE TABLE p_sources.uploads (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('receiving','validating','ready','refused','expired')),
  size_bytes BIGINT, sha256 TEXT, entries INT, storage_key TEXT, refused_reason TEXT,
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL
);
```

Provider-side additions: `p_vcs_github.apps (id, workspace_id, api_base, web_base, app_id, slug, client_id,
client_secret_sealed, private_key_sealed, webhook_secret_sealed, created_by, created_at)` for workspace Apps;
`p_vcs_gitlab.watches` gains `deploy_token_id`; new schemas `p_vcs_bitbucket.deliveries`, `p_vcs_gitea.deliveries`.
Every sealed column is listed in the plugin's `sealed_columns()`.

## 2. Contracts

- `crates/contracts/vcs`: `SourceCx { workspace, connection: ConnectionId, credential: Credential, base_url,
  internal_url }`; `Credential` enum (decision 3; `Debug` redacts); `CloneCredential`, `TreeEntry`, `CommitInfo`,
  `PullRequestInfo`, `RepoPermission`, `HookEvent`, `HookRef`, `KeyRef`; events `TAG_EVENT = "vcs.tag"`,
  `PULL_REQUEST_EVENT = "vcs.pull_request"`, `PACKAGE_EVENT = "vcs.package_published"` with typed payloads; the new
  `VcsProvider` methods with default bodies returning `OneError::Unsupported`; module `conformance` (scenarios as
  functions taking a provider factory + a scripted host, generated per provider crate by a macro, the
  `compute-conformance` pattern).
- `crates/contracts/resources`: `schema/source.schema.json` (`oneOf` git/image/upload/inline/none,
  `additionalProperties: false`), validated by the fail-closed validator H01 moved there.
- Slot `SourceCheckout` in `crates/contracts/vcs` (filled by `sources`): `checkout(resource, commit) ->
  CheckoutSpec`; H11 calls it from the build program. Slot `SourceResolver`: `head(resource) -> commit` (H10
  resolves "deploy latest").

## 3. Programs, consumers and schedules (H02)

| Name | Kind | Steps / behaviour |
|---|---|---|
| `sources.bindings_mirror` | consumer of `resource.created|updated|deleted` | upsert/delete the binding row from the spec's `source` block; ensure webhook for hosts that need one (child program `sources.hook_install`) |
| `sources.hook_install` | program, group `hook:<connection>:<repo>` (`Queue`) | `ensure_webhook` → store hook id + sealed secret → `add_deploy_key` when the host supports it → done; `NeedsHuman` on permission errors |
| `sources.route` | consumer of `vcs.push`, `vcs.tag` | lookup bindings → skip markers → watch paths (compare fallback) → append `source.changed` / `source.ref_deleted` + `last_seen_sha` |
| `sources.route_pr` | consumer of `vcs.pull_request` | per project with bindings → `author_permission` (cached per head SHA) → `source.pull_request` |
| `sources.git_poll` | schedule, 30 s | claim due bindings `FOR UPDATE SKIP LOCKED` in a short transaction, release, `resolve_ref` outside it, write the result (the "no transaction across a network call" rule) |
| `sources.image_poll` | schedule, 60 s | same shape over `image_watches`; HEAD/tags through `ImageRegistries` |
| `sources.upload_validate` | program | `stream` (storage object → validator) → `normalise` (tar.zst, strip root) → `store` → `ready` / `refused` |
| `sources.uploads_expire` | schedule, hourly | expire uploads past `expires_at` not referenced by a retained build (asks `BuildReferences` slot of H11; without H11, by age) |

## 4. Providers

- `vcs-github`: event dispatch grows (`push` with tag refs → `vcs.tag`; `pull_request`; `registry_package`); clone
  tokens `POST /app/installations/{id}/access_tokens` with `repositories: [name]`, `permissions: {contents: read}`;
  installation linking route `/v1/vcs-github/installations/link` (checks the person's `GET /user/installations`);
  manifest flow routes `/v1/vcs-github/apps/manifest` + `/apps/callback` (`POST /app-manifests/{code}/conversions`);
  webhook route `/v1/hooks/github/{app}` per workspace App.
- `vcs-gitlab`: hook update adds `tag_push_events`, `merge_requests_events`; deploy token creation
  `POST /projects/:id/deploy_tokens` (`read_repository`, expiry 1 year, renewed at 11 months by schedule).
- `vcs-bitbucket`: REST 2.0 client over `outbound::builder` (`api.bitbucket.org`); webhook create with secret;
  `X-Hub-Signature` verify; pull-request mapping.
- `vcs-gitea`: client over `outbound` with operator-named or user-supplied base URL (`public` rules on hosted);
  webhook `type: gitea` (works for Forgejo), signature headers both accepted; deploy keys API.
- `vcs-git`: smart-HTTP `info/refs?service=git-upload-pack` pkt-line parser (no shelling out), SSH via `russh`
  `git-upload-pack` advertisement only; host key pinning via `SourceCx`.

## 5. CLI packer (`crates/server/src/deploy_dir.rs`)

Walks the folder with `ignore` (MIT/Unlicense, used under MIT) honouring `.gitignore`, `.everignore`,
`.dockerignore`; hard excludes `.git/`, `.env`, `.env.*`; streams `tar` + `zstd`; prints counts; uploads by presigned
`PUT` above 100 MiB; then calls `deployments.deploy` (H10) with `source: { upload: upl_… }`.

## 6. Frontend (`packages/plugins/sources`)

Connections page (add per host, status, host key, reconnect); `SourcePicker` (connection → repo search → ref →
tree browser → scan button calling H11) exported for kind pages; binding health card (last delivery, last commit,
webhook/poll state, "check now"); upload drop zone with progress; image source form with a tag preview list. Live
through `useLiveQuery` on topic `sources`.

## 7. Tests

Unit: watch-path globs (property), skip markers, archive validator (fixture set), semver/regex tracking, pkt-line
parser, signature verifiers per host. Integration on real Postgres: routing with `vcs-fake` (truncated payloads,
renames, revoked access), poll claiming under concurrency, upload program with crash injection (H02 harness).
CI containers: Gitea, Forgejo, `sshd` + bare repo, smart-HTTP server (`git http-backend` behind a test server),
`registry-fake`. Live tier: GitHub, GitLab, Bitbucket fixtures recorded and replayed; real runs nightly.

## 8. Phases

1. Contract additions + `vcs-fake` + conformance kit; `sources` skeleton, connections, bindings mirror, routing of
   `vcs.push` for existing providers (A-H08-1, 3, 4, 5).
2. GitHub and GitLab growth: tags, pull requests, packages, clone tokens, deploy tokens, several installations
   (A-H08-6, 12, 13).
3. New providers `vcs-gitea`, `vcs-git` (polling, generic hooks, host keys), `vcs-bitbucket` (A-H08-2, 7, 8, 11).
4. Image sources (needs H11 phase 1: the `image-registry` contract) (A-H08-10).
5. Uploads, inline sources, overlays, `ever-one deploy --dir` (A-H08-9, 14).
6. Workspace GitHub Apps (manifest flow), console, docs (`docs/platform/sources.md`) (A-H08-15).
