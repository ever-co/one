# Data model 021

Three shapes: the **manifest** (`ever-app.json`, the contract is
[contracts/ever-app.schema.json](contracts/ever-app.schema.json)), the **registered row** (`p_apps.apps`), and the
**catalogue entry** the public API answers with.

## 1. The manifest (schema version 1)

`per env` = an object with `dev`, `stage` and `prod`, all three required. `some envs` = the same keys, at least one.

| Field | Type | Rule |
|---|---|---|
| `$schema` | string | ignored (for editors) |
| `schema_version` | `1` | |
| `id` | string | `^[a-z][a-z0-9-]*[a-z0-9]$`, 2–30: namespace `<id>-<env>`, objects `<id>-…` |
| `name` | string | 1–64, one line: no control character (C0, DEL, C1) and no U+2028/U+2029 (it is written into the rendered `kustomization.yaml`'s comment) |
| `description` | string | 1–500, one line |
| `repo` | string | `owner/name`; it fixes the secrets path, and no two loaded apps share it |
| `license` | string | an SPDX expression |
| `modes` | `["global"]` | `per_tenant` is reserved (refused) |
| `images` | role → string | `^ghcr\.io/ever-co/<name>$`, no tag; 1–10 roles; each run by a process; one role per repository; the last segment (the Image Updater alias in dev and stage) ≤ 47 characters. Production's digests are not in the manifest (spec §3.3 decision 17a) |
| `processes[]` | object | 1–10 |
| `processes[].name` | name | `^[a-z]([a-z0-9-]*[a-z0-9])?$`, ≤ 15; unique |
| `processes[].image` | name | a role of `images` |
| `processes[].command` | string[] | optional; the image's entrypoint otherwise; no secret-looking value, no secret flag given its value (`--password=…`, `--api-key …`; `$(NAME)` and `/file` paths are fine) |
| `processes[].args` | string[] | optional; the same rules as `command` |
| `processes[].ports[]` | `{name, port}` | name `^[a-z](-?[a-z0-9])*$` ≤ 15 (Kubernetes' IANA_SVC_NAME: no `--`), port 1024–65535; both unique per process |
| `processes[].replicas` | per env integer | 0–20 |
| `processes[].resources` | `{requests, limits}` of `{cpu, memory}` | Kubernetes quantities |
| `processes[].env` | name → string | pinned on the container (wins over ConfigMap and Secret); the rules of `env.*` |
| `processes[].probes` | `{port?, liveness?, readiness?, startup?}` | the port must exist; a process without ports has none |
| `processes[].termination_grace_seconds` | integer | 0–600, default 120 |
| `health` | `{liveness, readiness, startup?}` | paths; `startup` defaults to `liveness` |
| `routes[]` | object | 0–20 |
| `routes[].name` | name | unique |
| `routes[].host` | some envs host | DNS name; no `(host, path)` served twice anywhere; no host (served or planned) of another loaded app |
| `routes[].process`, `.port` | names | an existing process and one of its ports |
| `routes[].path` | `^/[A-Za-z0-9_/-]*$` | the prefix; no `.` or `~` (ingress-nginx's `strict-validate-path-type` refuses them in a Prefix path) |
| `routes[].sse` | boolean | SSE annotations; no `body_limit` |
| `routes[].public_paths` | path[] | under the route's path; bypass an access gate in front of the host |
| `routes[].body_limit` | `^[1-9][0-9]*[km]$` | default `10m` |
| `routes[].planned` | boolean | checked, never rendered |
| `env.all`, `env.dev`, `env.stage`, `env.prod` | name → string | the ConfigMap: `all`, then the env's on top; no secret key; no secret-looking name (a word `SECRET(S)`, `PASSWORD`, `PASSWD`, `TOKEN(S)`, `CREDENTIALS`, `KEY(S)`, `DSN`, or `PRIVATE_KEY`, `API_KEY`, `APIKEY`); no secret-looking value (`sk_live_`, `sk_test_`, `rk_live_`, `rk_test_`, `whsec_`, `-----BEGIN`, `ghp_`, `github_pat_`, `xoxb-`, `xoxp-`, or a URL with a password); a refusal never quotes the value |
| `secrets.store` | `openbao` | |
| `secrets.path` | per env | exactly `github/<repo>/env/<branch>/secrets` (`develop`, `stage`, `main`) |
| `secrets.keys` | name[] | 1–100, unique |
| `secrets.refresh` | `^[1-9][0-9]*[smh]$` | default `1h` |
| `database.engine` | `postgres` | |
| `database.mode` | `shared-cluster` / `own-cluster` | |
| `database.cluster` | name | default `pg`; required for an own cluster; a shared cluster other than `pg` needs `pooler: direct` (the fleet's poolers front `pg` only) |
| `database.name`, `.owner` | per env `^[a-z_][a-z0-9_]*$` | names distinct per env; owner defaults to the name; each is the id with `-` → `_` (`acme_shop`) or starts with it and `_`; none is another loaded app's on the same cluster |
| `database.pooler` | `session` / `transaction` / `direct` | default `session` (shared), `direct` (own) |
| `database.url_key` | name | default `DATABASE_URL`; must be a secret key |
| `identity.provider` | `rauthy` | |
| `identity.issuer` | `https://…` | |
| `identity.client_id` | per env | |
| `identity.secret_key` | name | a secret key |
| `identity.redirects[]` | `{route, path}` | a served route |
| `catalog` | `{title, tagline, icon, category, status?}` | ≤ 40 / ≤ 120 (both one line, as `name`) / lucide name / slug / `soon`·`beta`·`live` |

## 2. `p_apps.apps`

| Column | Type | |
|---|---|---|
| `id` | `TEXT PRIMARY KEY` | the manifest's id (checked by the same pattern) |
| `manifest` | `JSONB NOT NULL` | as submitted, after the checks passed; checked again once per version (`updated_at`) in each process, and the result kept |
| `registered_by` | `TEXT NOT NULL` | the staff account |
| `created_at`, `updated_at` | `TIMESTAMPTZ` | |

Writes: `PUT /v1/apps/{id}` only (upsert), one at a time (`LOCK TABLE … IN SHARE ROW EXCLUSIVE MODE`, which
leaves reads alone), with the audit row (`apps.registered` / `apps.updated`, target `app:<id>`) in the same
transaction. The audit data is `{name, repo, sha256, version, before, after}`: the SHA-256 of the manifest as
submitted, the new version, and what the manifest can reach before and after the write (`repo`, `images`,
`secrets_path`, each route's `host`, `path`, `public_paths` and `planned`, `database`; `before` is `null` on a
registration). Configuration values are not copied. A row's version is `updated_at` in microseconds
(`clock_timestamp()` under the lock, so each write moves it); it is the app's `ETag`. No delete.

## 3. The catalogue entry (`GET /v1/apps`, `GET /v1/apps/{id}`)

```json
{
  "id": "acme-shop",
  "name": "Acme Shop",
  "description": "…",
  "repo": "acme/shop",
  "license": "Apache-2.0",
  "modes": ["global"],
  "catalog": { "title": "Acme Shop", "tagline": "…", "icon": "shopping-bag", "category": "shopping", "status": "soon" },
  "status": "soon",
  "url": "https://shop.example.com",
  "source": "directory"
}
```

`url` is the production host of the first served, non-streaming route at `/`, or `null`. `source` is `directory` or
`registered`.

## 4. The render

`render(manifest, env, pins) → { path → contents }` (`pins`: production's digest per image, read in the GitOps
repository), the layout of spec §3.3 decision 11. Object names:

| Object | Name |
|---|---|
| Namespace | `<id>-<env>` |
| ConfigMap | `<id>-config` |
| ExternalSecret and its Secret | `<id>-env` |
| Deployment, Service | `<id>-<process>` (labels `app.kubernetes.io/{name,component,part-of}` = `<id>-<process>`, `<process>`, `<id>`) |
| Ingress | `<id>-<route>` |
| ArgoCD Application | `<id>-<env>` (namespace `argocd`) |
| CNPG Database | `<id>-<env>` (namespace `databases`) |
| Image Updater alias (dev and stage) | the image repository's last segment (`shop-server`) |
