# Spec 021: Ever One Apps — app manifests, the catalogue, and the render into GitOps (with the example app Acme Shop)

**Parents:**
- [spec 001 plan §3.11](../001-platform/plan.md): an app catalogue adds app entities with no core change. This spec is
  that plugin; it needs no hosting plane because it renders for the fleet's GitOps instead of running workloads itself
  (decision 3).
- The fleet's three-environment rule: `develop` → `:dev`, `stage` → `:stage`, `main` → `:prod`, plus `:sha-*`.
- Constitution I (a plugin, no sibling edges), III (addresses, not content: the platform stores the manifest, never
  secret values), VI, VII, IX, XII.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The app manifest** `ever-app.json` (schema version 1) and its **JSON Schema**, the contract | [`contracts/ever-app.schema.json`](contracts/ever-app.schema.json) (the same bytes as `crates/plugins/apps/schema/`) |
| **The checks**: the schema (a validator for the part of draft 2020-12 it uses, failing closed on any other keyword) and the cross-checks between fields | `apps::schema`, `apps::validate` |
| **The render**: an app and an environment → the files of the fleet's GitOps repository, a pure function | `apps::render`, `apps::readme` |
| **The `apps` plugin**: manifests from a configured directory and from `p_apps.apps`; the public catalogue, staff reads, staff registration | `crates/plugins/apps` |
| **The CLI**: `ever-one apps validate`, `ever-one apps render`, `ever-one apps schema` | `crates/server/src/apps.rs` |
| **The example app**: Acme Shop's manifest, and its render for dev, stage and prod committed as the render test's fixture | `examples/apps/acme-shop.app.json`, `examples/apps/rendered/acme-shop/` |
| The staff scope **`admin:apps`** | `admin` plugin |

## 2. User scenarios

1. **An operator deploys Acme Shop (P1).** They run `ever-one apps render examples/apps/acme-shop.app.json --env dev
   --out <GitOps checkout>`, read `apps/acme-shop-dev/README.md`, do its hand steps (pull secret, Postgres role,
   OpenBao keys, Rauthy client, DNS and the gate), and commit the rendered files to the GitOps repository. ArgoCD
   and, in dev and stage, the Image Updater do the rest. *Test:* the committed render equals the
   renderer's output; every pod follows the fleet's security rules.
2. **An app team changes its manifest (P1).** `ever-one apps validate ever-app.json` names every problem with its
   JSON Pointer and exits 1; `ever-one apps render … --check` exits 1 when the GitOps folder is not what the manifest
   renders. *Test:* each known-bad manifest fails with its own problem; the check fails on an edited file.
3. **The catalogue shows the app (P2).** `GET /v1/apps` lists Acme Shop's card (title, tagline, icon, category,
   status, production URL) for a website's apps page, with no configuration, secret path or database in it. Staff with
   `admin:read` read the full manifest and its render; staff with `admin:apps` register a manifest that does not come
   from the directory. *Test:* the e2e on real Postgres.
4. **An operator releases to production (P1).** They run `ever-one apps render … --env prod --digest
   server=sha256:… --out <GitOps checkout>`, or change the digest in the Deployment by hand, and commit it: one
   reviewed commit is the release. Any other production render keeps the digests it finds. *Test:* a production
   folder renders to itself after a hand-made release; production without a digest is refused; no production file
   carries an Image Updater annotation.

## 3. Decisions

### 3.1 What an App is

1. **An App is an external product hosted by Ever One**: its own repository, images, database and sign-in client,
   described by one manifest. `acme-shop` is the example. An App is not a Zero site (`hosting` serves those) and not a
   workspace's project: the catalogue is platform-wide.
2. **The manifest lives with the app** as `ever-app.json` at its repository's root. One ships Acme Shop's as an example,
   `examples/apps/acme-shop.app.json` (§9 Q21-1).
3. **Render, never apply.** One renders the GitOps resources; deploying stays a reviewed commit to
   the GitOps repository, applied by ArgoCD, as for every fleet app. One holds no
   credential for app namespaces, and a render cannot change the cluster. Opening the GitOps change itself, or applying
   directly, is a later spec (§9 Q21-2).
4. **Modes:** `global` (one deployment per environment serving every tenant) is built. `per_tenant` is in the schema
   and refused by the checks until a spec defines it (§9 Q21-15).
5. **Three environments.** `dev`, `stage`, `prod`, built from branch `develop`, `stage`, `main`. Dev and stage run
   the tag named after them; production runs a digest (decision 17a). A manifest names repositories, never tags or
   digests. Images are `ghcr.io/ever-co/*` only (§9 Q21-12).

### 3.2 The manifest (schema version 1)

6. **Fields** (the schema is the contract; [data-model.md](data-model.md) has every field):

   | Field | What it says |
   |---|---|
   | `schema_version`, `id`, `name`, `description`, `repo`, `license` | identity; `id` names the namespace `<id>-<env>` and every object |
   | `modes` | `["global"]` (`per_tenant` reserved) |
   | `images` | role → `ghcr.io/ever-co/<repo>`; dev and stage run the environment's tag, production a digest |
   | `processes[]` | `name`, `image` (a role), `command`, `args`, `ports[]` (`name`, `port`), `replicas` per env, `resources`, pinned `env`, `probes` (port and path overrides), `termination_grace_seconds` |
   | `health` | `liveness`, `readiness`, `startup` paths for every process with a probe port |
   | `routes[]` | `name`, `host` per env (an env left out has no such route), `process`, `port` (a port name), `path` (prefix), `sse`, `public_paths` (bypass an access gate in front of the host), `body_limit`, `planned` |
   | `env` | non-secret configuration: `all`, then `dev` / `stage` / `prod` on top |
   | `secrets` | `store: openbao`, `path` per env, `keys` the app expects, `refresh` |
   | `database` | `engine: postgres`, `mode` (`shared-cluster` / `own-cluster`), `cluster`, `name` and `owner` per env, `pooler` (`session` default, `transaction`, `direct`), `url_key` |
   | `identity` | `provider: rauthy`, `issuer`, `client_id` per env, `secret_key`, `redirects[]` (`route` + `path`) |
   | `catalog` | `title`, `tagline`, `icon` (lucide), `category`, `status` (`soon` / `beta` / `live`) |

7. **Explicit per-environment values**, no templating: every per-environment field is an object with `dev`,
   `stage` and `prod` (all three where the field is required per environment; `routes[].host` may leave one out).
8. **The cross-checks** (beyond what the schema says about each field alone): processes, ports, routes unique by
   name; a process's image role exists and every role is run by a process, one role per repository, and the
   repository's last segment (the Image Updater alias) is at most 47 characters; a route's process and port exist; a
   public path is under its route's path; an SSE route takes no `body_limit`; no `(host, path)` is served twice in
   any environment or across environments (one ingress controller serves every namespace); no configuration key is
   also a secret key (the ConfigMap would hide the secret); no configuration key looks like a secret (`SECRET`,
   `PASSWORD`, `TOKEN`, `CREDENTIALS`, `KEY`, `DSN`, `PRIVATE_KEY`, `API_KEY`); no configuration value, pinned
   value, command or argument looks like a secret (a Stripe, GitHub or Slack credential prefix, a PEM block, a URL
   with a password, a secret flag given its value), and no problem quotes such a value; the database URL key and the
   client-secret key are secret keys; the platform-pinned database URL is not also configured; the secrets path is
   exactly the repository's own, `github/<repo>/env/<branch>/secrets`; each environment has its own database, and
   every database and role name is the app's (its id, `-` → `_`, or that and `_…`); an own cluster has a name and
   uses `direct`, and so does a shared cluster other than `pg` (the fleet's poolers front `pg` only); redirects use
   served routes. Every problem is reported, each with its JSON Pointer.

   The schema keeps `name`, `description` and the card's `title` and `tagline` on one line (no control character,
   no U+2028/U+2029: the name is written into the rendered `kustomization.yaml`'s comment, and the render also
   blanks any such character), port names to Kubernetes' IANA_SVC_NAME (no `--`), and route paths to what
   ingress-nginx's `strict-validate-path-type` accepts in a Prefix path (letters, digits, `_`, `-`, `/`). The
   narrower pattern is right whether or not the controller runs with that validation on.

   **Against the other loaded apps** (the configured directory, the registered rows, the files given to one
   `ever-one apps validate`): no host (served or planned) of another app, not another app's repository (it fixes
   the secrets path), no database or role of another app on the same shared cluster.
9. **A schema validator in the crate, failing closed.** The workspace has no JSON Schema crate and the manifest
   needs a fixed set of keywords (`$ref`, `type`, `enum`, `const`, `properties`, `required`,
   `additionalProperties`, `propertyNames`, `min/maxProperties`, `items`, `min/maxItems`, `uniqueItems`, `pattern`,
   `min/maxLength`, `minimum`, `maximum`). Compiling a schema refuses any other keyword, so the schema can never ask
   for a check that silently does not happen. Patterns stay in the syntax `regex` and ECMA-262 read alike.
10. **Two copies of the schema, one test.** The image build copies only `crates/`, so the crate holds the copy it
    validates with (`crates/plugins/apps/schema/ever-app.schema.json`); the contract here is the same bytes, and a
    unit test fails when they differ.

### 3.3 The render

11. **Layout** (exactly the fleet GitOps repository's; `--out` is a checkout's root):

    ```text
    apps/<id>-<env>/cm-<id>-config.json             ConfigMap <id>-config          (sync wave -2)
    apps/<id>-<env>/externalsecret-<id>-env.json    ExternalSecret → Secret <id>-env (sync wave -2)
    apps/<id>-<env>/deploy-<process>.json           Deployment <id>-<process>
    apps/<id>-<env>/svc-<process>.json              Service <id>-<process> (processes with ports)
    apps/<id>-<env>/ing-<route>.json                Ingress <id>-<route> (served routes)
    apps/<id>-<env>/kustomization.yaml              the resources, in that order
    apps/<id>-<env>/README.md                       what runs, the configuration, the hand steps
    argocd/applications/<id>-<env>.json             the ArgoCD Application
    apps/databases/database-<id>-<env>.json         CNPG Database on the shared cluster
    ```

    `kustomization.yaml`, not `.json`: Kustomize reads only `kustomization.yaml`, `kustomization.yml` and
    `Kustomization`, and every app folder of the GitOps repository uses the first (§9 Q21-3). The README is written into the app
    folder only: a README at `--out` would overwrite the checkout's own.
12. **Pods follow the fleet pattern, not the manifest:** uid/gid 10001, `runAsNonRoot`, seccomp `RuntimeDefault`,
    `allowPrivilegeEscalation: false`, every capability dropped, `automountServiceAccountToken: false`,
    `imagePullSecrets: ghcr-pull`, `imagePullPolicy: Always`, rolling update with no unavailable pod, a 15 s
    pre-stop sleep, spread across nodes, `/healthz` startup and liveness and `/readyz` readiness probes on the probe
    port. A manifest cannot weaken them.
13. **Configuration precedence** as in the fleet's hand-written app folders: `envFrom` is `[secretRef, configMapRef]`, so the
    Git-controlled ConfigMap wins over any same-named key at the OpenBao path, and the container's pinned `env`
    wins over both.
14. **Secrets** are an ExternalSecret `dataFrom.extract` of the environment's OpenBao path over the
    `openbao` ClusterSecretStore (refresh `1h`, `creationPolicy: Owner`, `deletionPolicy: Retain`). `keys` documents
    and checks what the app expects; it does not narrow the extract.
15. **The database** on the shared cluster: the Database CR (`ensure: present`, reclaim `retain`), the
    ExternalSecret template that derives `<url_key>_SESSION` (host `pg-pooler-session`) or `<url_key>_POOLED`
    (`pg-pooler-apps`) from `<url_key>`, and the pods' `<url_key>` pinned from it. The role is created by hand
    before the `databases` Application syncs (a CNPG `Database` does not create its owner). An own cluster is
    a hand step in v1 (§9 Q21-13).
16. **Routes:** one Ingress per served route, class `nginx`, `ssl-redirect: false` (TLS ends at Cloudflare), body
    limit `10m` unless set. An `sse` route gets proxy buffering off, HTTP/1.1 and 3600 s read/send timeouts. An access
    gate in front of the hosts, and its exemptions, live at the edge provider, outside the GitOps repository: the README
    lists every host, every public path to exempt and every SSE path that needs the edge's cache bypass and compression
    off. A `planned` route is checked and listed, never rendered.
17. **The ArgoCD Application** per environment: destination `<id>-<env>`, source `apps/<id>-<env>` of
    the GitOps repository at `main`, automated sync with self-heal and **no prune**, `CreateNamespace=true`,
    `ServerSideApply=true`, retry 5 with backoff. In dev and stage, one Image Updater alias per image (its
    repository's last segment) with `allow-tags: regexp:^<env>$`, `update-strategy: digest`, write-back to `main`.
    In production, no `argocd-image-updater.argoproj.io/*` annotation.

    **17a. Production is pinned by digest.** Nothing moves production by itself: every production Deployment names
    its image as `<repository>[:<tag>]@sha256:…`, and a release is one reviewed commit that changes a digest. The
    GitOps repository holds the digests, not the manifest. A production render reads them in `apps/<id>-prod/`, the
    first that names an image winning, which is the order Argo CD applies them in:

    1. `.argocd-source-<id>-prod.yaml`, then `.argocd-source.yaml` (`kustomize.images`);
    2. `images` of `kustomization.yaml`;
    3. `image` in the Deployments of the processes that run it.

    It writes the reference it finds into the Deployments as it is written, tag included, so pinning an app that
    already runs a digest rolls no pod. A digest given for a role (`--digest`) replaces it. An image with no digest
    anywhere is refused, and so are Deployments that pin one image at two digests, an override file that sets an
    image to a moving tag or another repository, and a given digest that an override file would hide (Argo CD
    applies that file over the Deployments, and the render never writes it). Every refusal writes nothing.
18. **Deterministic, formatter-clean output.** Keys in a fixed order (`apiVersion`, `kind`, `metadata`, then
    sorted), two-space indentation, `\n`, a final newline, objects expanded and an array of scalars on one line when
    it fits in 100 columns: what Biome writes, so the committed render passes `biome check` unchanged and does not
    depend on `serde_json`'s map order.

### 3.4 The plugin

19. **Sources.** A directory (`{"apps":{"dir":"…"}}`: every `*.app.json`, `ever-app.json` and `app.json` in it,
    read at boot; a bad manifest, a duplicate id, or two manifests that claim one host, repository or database fail
    the boot) and the table `p_apps.apps` (registered through the API). On an id in both, the directory wins, and
    registering a directory id is refused (409). A registered row is checked again once per version (`updated_at`)
    in each process and the result kept, so the public catalogue does not validate every row on every request; a row
    that no longer passes (or that a directory app's claim now covers) is logged once and not served.
20. **The API** (routes under `/v1/apps`, [contracts/api.md](contracts/api.md)):
    - `GET /v1/apps`, `GET /v1/apps/{id}`: the **public catalogue** (no sign-in): id, name, description, repo,
      licence, modes, the card, its status, the production URL, the source. Nothing else: configuration, secret
      paths, key names and database names are an attacker's map, as `GET /v1/plugins` already decides for variable
      names.
    - `GET /v1/apps/{id}/manifest`, `GET /v1/apps/{id}/render?env=`: the full manifest and its render (production's
      at the digests given in `digest=`, since the route reads no repository), for elevated
      staff with `admin:read` (404 to everyone else, as every staff surface).
    - `PUT /v1/apps/{id}`: register or replace a manifest (body ≤ 256 KiB, the id must match), for elevated staff
      with **`admin:apps`**, a new scope in the `admin` plugin. 201 on create, 200 on replace, 400 with every problem,
      409 for a directory app or a claim on another loaded app's host, repository or database. A replace needs
      `If-Match` with the `ETag` of `GET …/manifest` (428 without it, 412 when the app changed since), so two staff
      cannot silently overwrite each other. Registrations run one at a time, and are audited as `apps.registered` /
      `apps.updated` in the same transaction, with the manifest's SHA-256 and what it can reach (repository, images,
      secrets path, hosts and gate exemptions, database) before and after. No delete in v1 (constitution X).
21. **No console page and no actions in v1.** The catalogue is platform-wide, while the action layer authorises in a
    workspace; a platform-scoped action and the console's catalogue page are follow-ups (§9 Q21-16, Q21-22).

### 3.5 Acme Shop's manifest

22. [`examples/apps/acme-shop.app.json`](../../examples/apps/acme-shop.app.json) says: process `server`
    (`ghcr.io/ever-co/shop-server`, `serve --roles api,worker,webhooks,live`, ports `http` 8080 and `admin` 8081); routes
    `web` (`shop[-dev|-stage].example.com/`, dashboard and the `/v1` API, public paths `/hooks/stripe`,
    `/hooks/shipping`, `/hooks/mail`, `/share/`), `live` (`/v1/live`, SSE), `admin` (`shop-admin[-dev|-stage].example.com`
    → port `admin`), `mcp` (`shop-mcp.example.com`, planned); namespace `acme-shop-<env>`; database `acme_shop_<env>` on the
    shared cluster through the session pooler (the shop needs real Postgres in every environment); secrets at its
    repository's own path (decision 8) with nine keys: the database URL, its own key and admin token, the sign-in
    client's secret, the Stripe keys and the mail keys; configuration for every environment (the company name,
    `ACME_SHOP_CURRENCY=eur`, `RUST_LOG=info`) and per environment (the public URL, the sign-in issuer and client id,
    `ACME_SHOP_CHECKOUT=fake`, the database pool size); the Rauthy client `acme-shop-<env>` with `/auth/callback` on
    the dashboard and admin hosts. §9 Q21-4 to Q21-11 give the reasons.

## 4. Plugin and crate surface

- **`crates/plugins/apps`** (T4, `ever-one-plugin-apps`): `schema` (the schema and its validator), `manifest`
  (types), `validate` (the checks), `render` + `readme` + `json` (the render), the plugin (`AppsPlugin`, capability
  `DbOwnSchema` + `PluginRoute`, schema `p_apps`, migration `20261106100000_apps.sql`). Dependencies: core,
  plugin-api, http-api, db, audit, the `staff` contract; `regex`. **No plugin depends on it**, and it depends on no
  plugin.
- **`crates/server`**: cargo feature `plugin-apps` (default on), the composition line, `ever-one apps` (absent
  without the feature: the command says so and exits 2).
- **`admin`**: scope `admin:apps` (Rust `SCOPES` and the web model's list and label).
- **Contracts touched:** `staff` (read). No contract is added: nothing else consumes apps yet.

## 5. CLI

```text
ever-one apps validate <manifest>...                              0 valid, 1 a problem, 2 an error
ever-one apps render <manifest> --env dev|stage|prod|all[,…] --out <dir> [--digest <role>=sha256:…[,…]] [--check]
ever-one apps schema                                              prints the JSON Schema
```

`--digest` names the digest an image runs in production (decision 17a): once per image, then for each release.
Production without one exits 2 and writes nothing, in every environment asked for.

`render` writes only its own files (it never deletes, so the Image Updater's `.argocd-source-*.yaml` survives) and
prints each path. It never writes over a folder it did not write: when an environment's `apps/<id>-<env>/` holds
anything (or its Application or Database file exists) and the folder's `kustomization.yaml` lacks the render's
marker comment, it exits 2 and writes nothing. `--check` writes nothing and exits 1 on any missing or different file. Neither needs a database
or the platform's configuration.

## 6. Acceptance criteria

| # | Criterion | Proof |
|---|---|---|
| A21-1 | The schema at `contracts/` is byte-identical to the crate's copy, and it compiles | unit |
| A21-2 | The validator implements every keyword the schema uses, each can fail, and an unknown keyword, an unresolvable `$ref` or a look-around pattern is refused at compile time | unit |
| A21-3 | Acme Shop's manifest is valid; each of the known-bad manifests (31 mutations, two committed files) fails with its own problem and pointer, and a near miss stays valid | unit |
| A21-4 | The render of Acme Shop for dev, stage and prod is the committed fixture, file for file, and the fixture passes `biome check` | unit + CI |
| A21-5 | Every rendered pod follows decision 12; the SSE route has the SSE annotations; a planned route renders nothing; the dev and stage Applications track each image at the environment's tag; production has no Image Updater annotation and names every image by a digest, kept from its folder (decision 17a); every JSON file names its namespace and the kustomization lists every resource | unit |
| A21-6 | `ever-one apps validate | render | render --check | schema` exit 0 / 1 / 2 as §5 says, on the built binary | integration (`crates/server/tests/apps_cli.rs`) + unit |
| A21-7 | The public catalogue shows the card and nothing of the configuration; manifest and render are 401 signed out, 404 to non-staff, 403 before step-up, 200 for elevated `admin:read`; `PUT` is 409 for a directory app or a claim on its host, 400 for another app's secrets path, 201 then 200 for a new one, 428 for a replace without `If-Match`, 412 for a create-only of an existing app or a stale `If-Match`, 400 with the pointer for a bad one or a mismatched id; both writes are audited with the manifest's SHA-256 and what it reaches before and after | e2e on Postgres (`e2e::apps`) |
| A21-8 | The plugin is removable: `cargo check -p ever-one-server --no-default-features` passes | CI |
| A21-9 | The tier check passes (no plugin edges) | `node tools/check-crate-tiers.mjs` |

## 8. Not in v1 (named)

Applying or opening the GitOps change from One; per-tenant deployments; own-cluster rendering (a CNPG `Cluster`);
NetworkPolicies, PodDisruptionBudgets, autoscaling, a metrics listener and its scrape config; volumes; the console
catalogue page and live updates; platform-scoped actions (MCP, assistant); an OpenAPI fragment for `/v1/apps`; deleting an app; images
outside `ghcr.io/ever-co`.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q21-1 | Home of an app's canonical manifest | `ever-app.json` at the app repository's root. `examples/apps/acme-shop.app.json` is the example One ships and tests against. The production catalogue is fed by `PUT /v1/apps/{id}` or a directory mounted into One. |
| Q21-2 | Deploying an app "with Ever One" | One renders and an operator commits the result to the GitOps repository. Opening the pull request or applying to the cluster is not in v1. |
| Q21-3 | Kustomization file name | `kustomization.yaml`: Kustomize does not read a `.json` name. |
| Q21-4 | The example's listener variables | `ACME_SHOP_BIND=0.0.0.0:8080` and `ACME_SHOP_ADMIN_BIND=0.0.0.0:8081`, pinned on the container. |
| Q21-5 | The example's image entrypoint | `ENTRYPOINT ["acme-shop"]` (the same pattern as `ever-one`), so the manifest sets `args` only. |
| Q21-6 | The example's replicas | 1 in every environment. |
| Q21-7 | `ACME_SHOP_CHECKOUT` | `fake` in every environment of the example; an installation that takes real payments sets `stripe`, and the pods then refuse to boot without the Stripe keys (fail closed). |
| Q21-8 | The example's images | `shop-server` only: it serves the dashboard and the admin listener. Another image becomes a process of its own; an image no process runs is refused by the checks. |
| Q21-9 | A separate host for the example's API | None: the API is `shop.example.com/v1`. A route can be added. |
| Q21-10 | `shop-mcp.example.com` | A planned route (prod only): checked and listed, never rendered. |
| Q21-11 | `/share/` (shared pages) | A public path: visitors reach it through short-lived links. |
| Q21-12 | Images outside `ghcr.io/ever-co` | Refused by the schema in v1. |
| Q21-13 | Own-cluster databases | Accepted by the schema, a hand step in the README; no CNPG `Cluster` is rendered. |
| Q21-14 | The example's database pool size | `ACME_SHOP_DB_POOL` per environment, within the session pooler's budget the README states. |
| Q21-15 | Per-tenant mode | Reserved in schema version 1 and refused by its checks; version 2 and spec 041 define it. |
| Q21-16 | The console catalogue page | Not in v1; the API is ready for a `packages/plugins/apps` page and for cards on a website. |
| Q21-17 | Who registers apps | Elevated staff with the `admin:apps` scope; reading full manifests needs `admin:read`. |
| Q21-18 | The example's OIDC redirect path | `/auth/callback` on the dashboard and admin hosts, one client per environment. |
| Q21-19 | An app with several images | An app with api, worker and web parts (their images and processes, an app host and an admin host per environment) fits the manifest format unchanged. |
| Q21-20 | `RUST_LOG` for the example | `info`. |
| Q21-21 | Where the access-gate configuration is checked | Nowhere automatic: a gate in front of the hosts lives at the edge provider; the README lists hosts, public paths and SSE paths per environment. |
| Q21-22 | MCP and assistant exposure (constitution IX) | Not in v1: the action layer authorises in a workspace, while the catalogue is platform-wide. |

## 10. Constitution check

I (one plugin, removable by its cargo feature, no sibling edges; the staff check goes through the `staff`
contract), II (no new third-party dependency: `regex` is already in the workspace), III (the platform stores
manifests: addresses and names, never a secret value), VI (this spec, maintainer-approved), VII (spec,
README per environment, quickstart, unit, integration and e2e tests; every absence assertion has a known-bad
control), VIII (nothing new is required to run One), IX (REST and CLI now; MCP/assistant named as a follow-up),
X (no delete; the render never deletes), XII (the README and this spec say what is rendered and what is left by
hand).
