# Contract: the `apps` API (`/v1/apps`)

Errors are RFC 9457 problem+json, as every Ever One route. Staff routes answer **404** to anyone who is not staff
with the scope (staff surfaces do not reveal that they exist) and **403** to staff who have not stepped up
(`POST /v1/admin/elevate`).

| Method and path | Who | Answer |
|---|---|---|
| `GET /v1/apps` | anyone | `200` `[CatalogEntry]`, sorted by id |
| `GET /v1/apps/{id}` | anyone | `200` `CatalogEntry`; `404` |
| `GET /v1/apps/{id}/manifest` | elevated staff, `admin:read` | `200` `{"source": "directory" \| "registered", "manifest": <the manifest as written>, "etag": "\"<version>\"" \| null}`, and the `ETag` header for a registered app; `401` signed out; `404` |
| `GET /v1/apps/{id}/render?env=dev\|stage\|prod[&digest=<role>=sha256:…,…]` | elevated staff, `admin:read` | `200` `{"env": "dev", "files": {"<path>": "<contents>"}}` (exactly what `ever-one apps render` writes); `400` another env, `prod` without a digest for every image role (this route reads no repository, so it has none to keep), or a `digest` with another env; `404` |
| `PUT /v1/apps/{id}` | elevated staff, `admin:apps` | body: the manifest (≤ 256 KiB). `201` `CatalogEntry` registered; `200` replaced; both with the new `ETag`. `400` every problem (`"/routes/0/process: no process named `api`"; …`) or the body's id is not the path's; `409` the id comes from the configured directory, or the manifest claims a host, the repository or a database of another loaded app (each problem); `428` the app is registered and the request has no `If-Match`; `412` the `If-Match` is not the app's current `ETag` (someone changed it since it was read), an `If-Match` for an app that is not registered, or `If-None-Match: *` for one that is; `404` not staff |

Replacing a registered app: read `GET /v1/apps/{id}/manifest`, send its `etag` back as `If-Match`. A second writer
holding the same `ETag` gets `412` instead of silently overwriting the first writer's change. `If-Match: *` replaces
whatever is there; weak tags (`W/"…"`) never match.

`CatalogEntry`: see [data-model.md §3](../data-model.md#3-the-catalogue-entry-get-v1apps-get-v1appsid). It never
carries configuration, secret paths, key names, database names or the sign-in client.

Configuration (`ONE_PLUGIN_CONFIG`): `{"apps": {"dir": "<directory>"}}`, optional. Every `*.app.json`,
`ever-app.json` and `app.json` directly in it is read at boot; a manifest that fails the checks, two with one id, or
two that claim one host, repository or database, fail the boot with each problem and its file. A registered row
that a directory app's claim now covers is logged and not served (the directory wins).
