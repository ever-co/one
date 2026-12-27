# Contract: `ever-one apps`

No database, no platform configuration. Exit codes: **0** done, **1** a manifest problem or a `--check`
difference, **2** the command could not run (an unreadable file, an unknown environment, a folder under `--out`
the render did not write, a production image without a digest, a build without the `plugin-apps` feature).

```text
ever-one apps validate <manifest>...
```

Checks each manifest against the schema and the cross-checks, and the manifests of different apps against each
other (no host, repository or shared-cluster database claimed twice; two files with one id are two versions of one
app and are not compared). stdout: `<file>: ok (<name> `<id>`: N process(es), N route(s), N ingress(es) over dev,
stage and prod)` per valid file. stderr: `<file>: <pointer>: <problem>` per problem, every problem of every file.
A problem never quotes a value that looks like a secret.

```text
ever-one apps render <manifest> --env <envs> --out <dir> [--digest <role>=sha256:<digest>[,…]] [--check]
```

`<envs>`: `dev`, `stage`, `prod`, comma-separated or repeated, or `all`. Writes the layout of spec §3.3 decision
11 under `<dir>` (a checkout of the GitOps repository, or a scratch folder), creating folders, printing each path. It
writes only its own files and deletes nothing. Before writing anything it checks every chosen environment: when
`apps/<id>-<env>/` holds anything, or `argocd/applications/<id>-<env>.json` or
`apps/databases/database-<id>-<env>.json` exists, the folder's `kustomization.yaml` must carry the render's marker
(a comment line with ``Rendered by `ever-one apps render` ``); otherwise it exits 2 and writes nothing, so a folder
the fleet keeps by hand, or another app's, is never overwritten. With `--check` it writes nothing: stdout `N
file(s) under <dir> match the render of <manifest>`, or exit 1 with each missing or different file on stderr.

**Dev and stage** run the environment's tag, and their Application carries the Image Updater's annotations.

**Production is pinned** (spec §3.3 decision 17a): its Application carries no `argocd-image-updater.argoproj.io/*`
annotation, and every Deployment names its image by digest.

| Production image | What the render writes |
|---|---|
| pinned under `<dir>`, no `--digest` | the reference it finds in `apps/<id>-prod/`, as it is written (`.argocd-source-*.yaml`, then `kustomization.yaml`'s `images`, then the Deployments) |
| `--digest <role>=sha256:<64 hexadecimal digits>` (repeat it, or separate with commas) | `<repository>:prod@sha256:…`; nothing changes when the image already has that digest |
| no digest anywhere, or two in the Deployments | exit 2, naming each image; nothing is written in any environment |
| `--digest` gives one digest, `.argocd-source-*.yaml` another | exit 2: Argo CD applies that file over the Deployments, so change the digest there and render again, or delete the file first |
| `.argocd-source-*.yaml` sets the image to a tag alone, or to another repository | exit 2, naming the file |

`--digest` without `prod` among the environments exits 2. With `--check`, production is compared at the digests
`<dir>` holds, so a release made by changing only the digest in the Deployments still matches.

```text
ever-one apps schema
```

Prints the manifest's JSON Schema (`ever-app.json`, version 1).
