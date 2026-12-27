# acme-shop-prod

**Acme Shop** (`acme/shop`, Apache-2.0) as an Ever One App, environment `prod`: namespace `acme-shop-prod`, built from
branch `main`. Its images are pinned by digest, and nothing updates them by
itself: see "Release" below.

Rendered by `ever-one apps render` (Ever One spec 021) from the app manifest. Change the
manifest and render again; by hand, change only the image digests.

## What runs

| Process | Image | Replicas | Ports | Arguments |
|---|---|---|---|---|
| `server` | `ghcr.io/ever-co/shop-server` | 1 | `http` 8080, `admin` 8081 | `serve --roles api,worker,webhooks,live` |

| Route | Host | Path | To | Notes |
|---|---|---|---|---|
| `web` | `shop.example.com` | `/` | `server:http` | body limit 10m; outside the gate: `/hooks/stripe`, `/hooks/shipping`, `/hooks/mail`, `/share/` |
| `live` | `shop.example.com` | `/v1/live` | `server:http` | SSE: proxy buffering off, HTTP/1.1, 3600 s timeouts |
| `admin` | `shop-admin.example.com` | `/` | `server:admin` | body limit 10m |

Planned, not rendered yet: `mcp` (prod `shop-mcp.example.com`).

## Release

A release is one reviewed commit that changes an image's digest in the Deployment of every
process that runs it (`deploy-server.json`). Edit it there, or render again with
`--digest <image role>=sha256:<digest>`. A render without `--digest` keeps the digests it finds
here. The Argo CD Application has no Image Updater annotation, so nothing else moves
production.

While this folder holds `.argocd-source-acme-shop-prod.yaml`, Argo CD applies the digests in it over the
Deployments': change them in that file and render again, or delete it once the Deployments carry
the same image references (the pods do not roll).

## Configuration and precedence

ConfigMap `acme-shop-config`:

| Key | Value |
|---|---|
| `ACME_SHOP_CHECKOUT` | `fake` |
| `ACME_SHOP_COMPANY` | `Acme Inc.` |
| `ACME_SHOP_CURRENCY` | `eur` |
| `ACME_SHOP_DB_POOL` | `10` |
| `ACME_SHOP_FREE_SHIPPING` | `nl,be` |
| `ACME_SHOP_MIGRATE` | `1` |
| `ACME_SHOP_OIDC_CLIENT_ID` | `acme-shop` |
| `ACME_SHOP_OIDC_ISSUER` | `https://auth.example.com` |
| `ACME_SHOP_PUBLIC_URL` | `https://shop.example.com` |
| `RUST_LOG` | `info` |

Secret `acme-shop-env` is an ExternalSecret of every key at the OpenBao path (refresh 1h).
`envFrom` is `[secretRef, configMapRef]`: on a duplicate key the ConfigMap wins over the
Secret, and the container's `env` wins over both.
Pinned on `server`: `ACME_SHOP_ADMIN_BIND`, `ACME_SHOP_BIND`, `DATABASE_URL` (from `DATABASE_URL_SESSION`).

## Steps left to do by hand

Agree the change with the cluster's operators before applying it.

1. **Images.** `ghcr.io/ever-co/shop-server` must exist at the pinned digest: the `main` build of `acme/shop` pushes it (run the
   repository's image build for that branch). Until then the pods sit in `ImagePullBackOff`,
   which is harmless.
2. **Pull secret `ghcr-pull`** in namespace `acme-shop-prod`, with read access to the private images.
   The first sync creates the namespace (`CreateNamespace=true`); add the secret after it and
   the pods retry.
3. **Postgres role `acme_shop_prod`** on CNPG cluster `pg` (namespace `databases`), before the
   `databases` Application is synced (a CNPG `Database` does not create its owner):

   ```sql
   CREATE ROLE acme_shop_prod LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
     CONNECTION LIMIT 20 PASSWORD '<generated>';
   ```

   Then sync `databases` (manual sync, prune off): `apps/databases/database-acme-shop-prod.json`
   creates database `acme_shop_prod` owned by `acme_shop_prod` (reclaim `retain`). As the owner, the role
   creates its own schemas; the password goes only into OpenBao.
4. **OpenBao KV path `github/acme/shop/env/main/secrets`.** Every key there lands in Secret `acme-shop-env`. Expected:
   - `DATABASE_URL` = `postgres://acme_shop_prod:<password>@pg-rw.databases.svc:5432/acme_shop_prod`.
     The ExternalSecret derives `DATABASE_URL_SESSION`, the session pooler's URL, from it, and the
     pods receive that as `DATABASE_URL`.
   - `ACME_SHOP_SECRET_KEY`
   - `ACME_SHOP_STRIPE_SECRET_KEY`
   - `ACME_SHOP_STRIPE_PUBLISHABLE_KEY`
   - `ACME_SHOP_MAIL_API_KEY`
   - `ACME_SHOP_STRIPE_WEBHOOK_SECRET`
   - `ACME_SHOP_MAIL_WEBHOOK_SECRET`
   - `ACME_SHOP_OIDC_CLIENT_SECRET`: the secret of the Rauthy client `acme-shop-prod`
   - `ACME_SHOP_ADMIN_TOKEN`
5. **Rauthy client `acme-shop-prod`** on `https://auth.example.com`, with the redirect URIs:
   - `https://shop.example.com/auth/callback`
   - `https://shop-admin.example.com/auth/callback`
6. **Cloudflare** (the operator's DNS settings, not this repository):
   - DNS: a proxied CNAME to the cluster's tunnel for `shop.example.com`, `shop-admin.example.com`.
   - An access gate on every one of them, if the operator wants one.
   - Gate exemptions (each carries its own authentication: provider signatures,
     short-lived links): `shop.example.com/hooks/stripe*`, `shop.example.com/hooks/shipping*`, `shop.example.com/hooks/mail*`, `shop.example.com/share/*`.
   - SSE edge rules on `shop.example.com/v1/live*`: cache bypass and compression off (a cache or a
     compressor buffers the stream).
7. **ArgoCD.** Commit `apps/acme-shop-prod/`, `argocd/applications/acme-shop-prod.json`, `apps/databases/database-acme-shop-prod.json` to the deployment repository (`https://git.example.com/acme/deploy.git`).

Connection budget: `pg-pooler-session` limits the connections of each (database, user): keep
the processes' pools within the operator's limit.
