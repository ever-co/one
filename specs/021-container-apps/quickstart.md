# Quickstart 021: describe, check and render an App

## 1. Write the manifest

At the app repository's root, `ever-app.json` (Acme Shop's is
[`examples/apps/acme-shop.app.json`](../../examples/apps/acme-shop.app.json)). For an editor's completion, write the
schema beside it (`ever-one apps schema > ever-app.schema.json`) and point at it:

```json
{ "$schema": "./ever-app.schema.json", "schema_version": 1, "id": "my-app", … }
```

## 2. Check it

```bash
cargo run -q -p ever-one-server -- apps validate ever-app.json
# ever-app.json: ok (My App `my-app`: 1 process(es), 2 route(s), 6 ingress(es) over dev, stage and prod)
```

Each problem comes with its JSON Pointer:

```text
ever-app.json: /routes/0/process: no process named `api`
ever-app.json: /env/all/MY_APP_API_TOKEN: `MY_APP_API_TOKEN` looks like a secret: list it in `secrets.keys` instead
```

## 3. Render it into a GitOps checkout

```bash
cargo run -q -p ever-one-server -- apps render ever-app.json --env dev --out ../gitops
```

It writes `apps/my-app-dev/` (ConfigMap, ExternalSecret, Deployments, Services, Ingresses, `kustomization.yaml`,
`README.md`), `argocd/applications/my-app-dev.json` and, on the shared database cluster,
`apps/databases/database-my-app-dev.json`. It never deletes, so the Image Updater's `.argocd-source-*.yaml` stays,
and it never writes over a folder it did not write (exit 2, nothing written): pick an id no other app uses.

Stage is the same with `--env stage`. Production is pinned by digest, so its first render names the digest of each
image role:

```bash
cargo run -q -p ever-one-server -- apps render ever-app.json --env prod --digest server=sha256:… --out ../gitops
```

Its Argo CD Application has no Image Updater annotation: a build of `main` changes nothing in production until you
release it (step 6).

## 4. Do the hand steps, then commit

Read `apps/my-app-dev/README.md`: images built, `ghcr-pull` in the namespace, the Postgres role before the
`databases` sync, the OpenBao keys, the Rauthy client, DNS, the access gate and its exemptions, the SSE edge rules. Then
commit the rendered files to the GitOps repository.

## 5. Keep it current

```bash
cargo run -q -p ever-one-server -- apps render ever-app.json --env all --out ../gitops --check
```

exits 1 when the folder is not what the manifest renders: run it in the app's CI, or before a change to the GitOps
repository. Production is compared at the digests the folder holds.

## 6. Release to production

```bash
cargo run -q -p ever-one-server -- apps render ever-app.json --env prod --digest server=sha256:… --out ../gitops
```

changes the digest in the Deployment of every process that runs the image; changing it there by hand gives the same
files. Commit it: that one reviewed commit is the release. A render without `--digest` keeps the digests it finds.

**A production app rendered before this rule** has the Image Updater's annotations and its digest in
`apps/my-app-prod/.argocd-source-my-app-prod.yaml`. Render it once without `--digest`: the annotations go, and the
Deployments take the reference Argo CD already applies from that file, so no pod rolls. From then on either keep the
file and change the digests in it (then render, so the Deployments follow), or delete it once the render is committed
and change them in the Deployments.

## 7. In the catalogue

With `{"apps":{"dir":"/path/to/manifests"}}` in `ONE_PLUGIN_CONFIG` (it reads `*.app.json`, `ever-app.json` and
`app.json`), or after an elevated staff member with `admin:apps` runs `PUT /v1/apps/my-app` with the manifest,
`GET /v1/apps` lists the card. To replace a registered app, send the `etag` of `GET /v1/apps/my-app/manifest` as
`If-Match`: without it the replace is refused (428), and with a stale one too (412).

## Acme Shop

```bash
cargo run -q -p ever-one-server -- apps render examples/apps/acme-shop.app.json --env all \
  --out examples/apps/rendered/acme-shop --check
```

The committed render is the fixture of `render::tests::the_acme_shop_fixture_is_the_render`; after changing the
manifest or the renderer, `UPDATE_GOLDEN=1 cargo test -p ever-one-k8s-render` rewrites it.
