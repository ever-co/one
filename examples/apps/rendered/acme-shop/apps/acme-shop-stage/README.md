# acme-shop-stage

**Acme Shop** (`acme/shop`, Apache-2.0) as an Ever One App, environment `stage`: namespace `acme-shop-stage`, built from
branch `stage` as `:stage` (CI also pushes `:sha-<sha>`, which nothing deploys).

Rendered by `ever-one apps render` (Ever One spec 021) from the app manifest. Change the
manifest and render again; do not edit these files by hand.

## What runs

| Process | Image | Replicas | Ports | Arguments |
|---|---|---|---|---|
| `server` | `ghcr.io/ever-co/shop-server:stage` | 1 | `http` 8080, `admin` 8081 | `serve --roles api,worker,webhooks,live` |

| Route | Host | Path | To | Notes |
|---|---|---|---|---|
| `web` | `shop-stage.example.com` | `/` | `server:http` | body limit 10m; outside the gate: `/hooks/stripe`, `/hooks/shipping`, `/hooks/mail`, `/share/` |
| `live` | `shop-stage.example.com` | `/v1/live` | `server:http` | SSE: proxy buffering off, HTTP/1.1, 3600 s timeouts |
| `admin` | `shop-admin-stage.example.com` | `/` | `server:admin` | body limit 10m |

Planned, not rendered yet: `mcp` (prod `shop-mcp.example.com`).

## Configuration and precedence

ConfigMap `acme-shop-config`:

| Key | Value |
|---|---|
| `ACME_SHOP_CHECKOUT` | `fake` |
| `ACME_SHOP_COMPANY` | `Acme Inc.` |
| `ACME_SHOP_CURRENCY` | `eur` |
| `ACME_SHOP_DB_POOL` | `4` |
| `ACME_SHOP_FREE_SHIPPING` | `nl,be` |
| `ACME_SHOP_MIGRATE` | `1` |
| `ACME_SHOP_OIDC_CLIENT_ID` | `acme-shop-stage` |
| `ACME_SHOP_OIDC_ISSUER` | `https://auth-stage.example.com` |
| `ACME_SHOP_PUBLIC_URL` | `https://shop-stage.example.com` |
| `RUST_LOG` | `info` |

Secret `acme-shop-env` is an ExternalSecret of every key at the OpenBao path (refresh 1h).
`envFrom` is `[secretRef, configMapRef]`: on a duplicate key the ConfigMap wins over the
Secret, and the container's `env` wins over both.
Pinned on `server`: `ACME_SHOP_ADMIN_BIND`, `ACME_SHOP_BIND`, `DATABASE_URL` (from `DATABASE_URL_SESSION`).

## Steps left to do by hand

Agree the change with the cluster's operators before applying it.

1. **Images.** `ghcr.io/ever-co/shop-server:stage` must exist: the `stage` build of `acme/shop` pushes the tag (run the
   repository's image build for that branch). Until then the pods sit in `ImagePullBackOff`,
   which is harmless.
2. **Pull secret `ghcr-pull`** in namespace `acme-shop-stage`, with read access to the private images.
   The first sync creates the namespace (`CreateNamespace=true`); add the secret after it and
   the pods retry. The Image Updater polls with a registry credential of its own, which must
   read the images too.
3. **Postgres role `acme_shop_stage`** on CNPG cluster `pg` (namespace `databases`), before the
   `databases` Application is synced (a CNPG `Database` does not create its owner):

   ```sql
   CREATE ROLE acme_shop_stage LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
     CONNECTION LIMIT 20 PASSWORD '<generated>';
   ```

   Then sync `databases` (manual sync, prune off): `apps/databases/database-acme-shop-stage.json`
   creates database `acme_shop_stage` owned by `acme_shop_stage` (reclaim `retain`). As the owner, the role
   creates its own schemas; the password goes only into OpenBao.
4. **OpenBao KV path `github/acme/shop/env/stage/secrets`.** Every key there lands in Secret `acme-shop-env`. Expected:
   - `DATABASE_URL` = `postgres://acme_shop_stage:<password>@pg-rw.databases.svc:5432/acme_shop_stage`.
     The ExternalSecret derives `DATABASE_URL_SESSION`, the session pooler's URL, from it, and the
     pods receive that as `DATABASE_URL`.
   - `ACME_SHOP_SECRET_KEY`
   - `ACME_SHOP_STRIPE_SECRET_KEY`
   - `ACME_SHOP_STRIPE_PUBLISHABLE_KEY`
   - `ACME_SHOP_MAIL_API_KEY`
   - `ACME_SHOP_STRIPE_WEBHOOK_SECRET`
   - `ACME_SHOP_MAIL_WEBHOOK_SECRET`
   - `ACME_SHOP_OIDC_CLIENT_SECRET`: the secret of the Rauthy client `acme-shop-stage`
   - `ACME_SHOP_ADMIN_TOKEN`
5. **Rauthy client `acme-shop-stage`** on `https://auth.example.com`, with the redirect URIs:
   - `https://shop-stage.example.com/auth/callback`
   - `https://shop-admin-stage.example.com/auth/callback`
6. **Cloudflare** (the operator's DNS settings, not this repository):
   - DNS: a proxied CNAME to the cluster's tunnel for `shop-stage.example.com`, `shop-admin-stage.example.com`.
   - An access gate on every one of them, if the operator wants one.
   - Gate exemptions (each carries its own authentication: provider signatures,
     short-lived links): `shop-stage.example.com/hooks/stripe*`, `shop-stage.example.com/hooks/shipping*`, `shop-stage.example.com/hooks/mail*`, `shop-stage.example.com/share/*`.
   - SSE edge rules on `shop-stage.example.com/v1/live*`: cache bypass and compression off (a cache or a
     compressor buffers the stream).
7. **ArgoCD.** Commit `apps/acme-shop-stage/`, `argocd/applications/acme-shop-stage.json`, `apps/databases/database-acme-shop-stage.json` to the deployment repository (`https://git.example.com/acme/deploy.git`). The Image Updater then
   writes `.argocd-source-acme-shop-stage.yaml` (the digest pin) into the folder: leave that file alone.

Connection budget: `pg-pooler-session` limits the connections of each (database, user): keep
the processes' pools within the operator's limit.
