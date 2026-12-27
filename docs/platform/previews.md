---
title: "Previews"
description: "A copy of a project per pull request or branch: trust and approvals, databases and seeds, caps, lifetime, sleep, and the API, CLI and MCP tools."
sidebar_position: 13
---

A **preview** is a copy of a project for one ref: a pull request, a branch, a tag or a commit. Each app,
static site and stack of the project's template environment gets its own instance in the project's `preview`
environment, deployed at the ref. The preview is removed when its pull request closes, when it goes idle or
grows old, or when someone removes it. Its addresses stay reserved for the ref, so a reopened pull request
gets them back.

Previews are off by default: a project makes previews only when someone asks for one, until its settings turn
pull-request previews on.

## Asking for a preview

```bash
ever-one previews create shop feature/login          # a branch's head
ever-one previews create shop pr:42                   # a pull request
ever-one previews create shop feature/login --image registry.example.com/shop@sha256:…   # an image CI built
ever-one previews list shop
```

The console has the same under **Project → Deliver → Previews**. Asking again for the same ref updates the
preview: it deploys the new commit or image. A burst of updates deploys only the last one.

The **template environment** is the project's `staging`, else `development`, else `production`, unless the
settings name one. Only apps, static sites and stacks are copied; databases follow the
[database modes](#databases).

## Pull requests and trust

With `pull_requests: on`, every pull request the filters let through gets a preview. The filters are labels,
base branches and drafts. Each preview reports back on the pull request:
- one commit status, which links the preview's page;
- one comment, edited in place, with the preview's addresses and state.

The comment never carries a secret, a variable's value, a log line or a failure's text. A failure shows only
its code, such as `seed-failed`; the details are on the preview's page.

A pull request is **trusted** when its head is in the repository itself and its author may write to it.
Anything else is **untrusted**: a fork, a read-only author, or a bot the project does not list. What an
untrusted pull request gets is the `untrusted` setting:

| `untrusted` | What happens |
|---|---|
| `off` (default) | Nothing is built; the comment says why. |
| `approve` | A member approves each head commit (the console's **Approve this commit**, or a `/ever preview` comment). It then builds that commit only; a new push waits for a new approval. |
| `build-without-secrets` | It builds automatically, under the rules below. |

An untrusted preview builds only on builders labelled `ever.untrusted-builds=true`, and gets no secret at build
or run time. No deploy hook deploys it, and it never shares a database. When the workspace pushes to a registry
whose grants do not narrow the credential (GHCR, Docker Hub, ECR, GAR and the other `oci` registries but `acr`),
builds refuse its build. So an untrusted preview whose template builds from source fails before anything is made,
with the code `untrusted-registry`, which the pull request's comment shows; one that deploys an image by digest
is not refused. Previews ask the builds whether they would refuse, so an installation whose builds run locally
(the `builds` plugin's `registry: local`) pushes nowhere and refuses nothing. See
[Untrusted builds and the registry](builds.md#untrusted-builds-and-the-registry).

Only the `builds` plugin answers in an installation. The fake deploy plugin can answer in its place, and it
refuses nothing, but it builds nothing real and hands out no credential, and it starts only on a loopback
installation (one that serves this machine alone). Whoever answers, the build checks the registry again before it
pushes, so a refusal missed here comes at the deployment's build step instead, after the instances are made.

## Databases

`previews.databases` names a mode per template database:

| Mode | What the preview gets |
|---|---|
| `database` | Its own logical database on the preview environment's database server (the default when that environment has one of the same engine). |
| `instance` | Its own database server (the default otherwise). |
| `shared` | The template's own database, which the preview reads and writes. Only a trusted preview of a non-production, non-protected template may share; the comment warns about it. |

`database` and `instance` wait for managed database engines on a target, and `copy` and `fork` wait for
restores and forks. Until then, a preview's references to such a database fail by name.

## Seeds

A seed loads data into a new preview:

```json
"seed": {
  "command": ["./bin/seed", "--small"],
  "process": "web",
  "when": "created",
  "timeout_seconds": 900,
  "data": { "kind": "repo_file", "path": "db/seed.sql" }
}
```

It runs as a release command after the switch, after the template's own migrations. It runs in the instance of
the first app that has the named process, or the first app when no process is named. `created` runs it at the
instance's first deployment, and `every_deploy` at each one. The data reaches the command as `EVER_SEED_FILE`
(a repository path) or `EVER_SEED_OBJECT` (a storage key), which the command loads itself. A failing seed fails
the preview as `seed-failed`; its last lines are on the preview's page.

## Caps

- **`max_active`** (5, up to 50): previews of the project that run at once. Past it, a preview is **limited**:
  nothing is made, and it starts when another is removed or the limit is raised.
- **`size`** (`replicas: 1, cpu_millis: 500, memory_mib: 512`): each process of a preview's apps and stacks runs
  at most this. The template keeps its own sizes.

## Lifetime

Every hour, Ever One removes the previews that are past their expiry or idle:

- **Max age** (`max_age_days`, 30): from creation. **Keep 30 more days** (`ever-one previews extend <id>`)
  moves the expiry 30 days on.
- **Idle** (`idle_ttl_days`, 7): days without a deploy. A preview that never deployed counts from its creation.
- **Sleep** (`sleep_after_hours`, off): a preview neither deployed nor woken for that long stops its processes.
  Its release and addresses stay. **Wake** (`ever-one previews wake <id>`), or any deploy, starts it again.

Every night, Ever One also asks each open pull request's host how it stands. It removes the previews of pull
requests that closed while their webhook was lost, and the instances that a removed preview left behind.

## Settings

```bash
ever-one previews settings shop
ever-one previews settings shop --set '{"pull_requests":"on","untrusted":"approve","max_active":3}'
```

`--set` (and `PUT /v1/previews/settings?project=shop`) replaces the settings: a key left out takes its
default. The console's settings form keeps the keys it does not show.

## API, CLI and MCP

| Action | REST | Needs |
|---|---|---|
| `previews.list` | `GET /v1/previews?project=…` | `previews:read` |
| `previews.get` | `GET /v1/previews/{id}` | `previews:read` |
| `previews.create` | `POST /v1/previews` | `previews:manage` |
| `previews.destroy` | `POST /v1/previews/{id}/destroy` | `previews:manage` |
| `previews.approve` | `POST /v1/previews/{id}/approve` (`head_sha`) | `previews:approve` |
| `previews.wake` | `POST /v1/previews/{id}/wake` | `previews:manage` |
| `previews.extend` | `POST /v1/previews/{id}/extend` | `previews:manage` |
| `previews.settings_get` | `GET /v1/previews/settings?project=…` | `previews:read` |
| `previews.settings_set` | `PUT /v1/previews/settings?project=…` | `previews:manage` |

Each action is also an MCP tool (`previews__list`, …) and a `ever-one previews` subcommand, and is described in
`/v1/openapi.json`. The topic `previews:<workspace>` carries `preview.created`, `preview.pending_approval`,
`preview.ready`, `preview.failed`, `preview.limited`, `preview.sleeping` and `preview.destroyed`. Each event
holds `id`, `project_id`, `ref_key`, `status`, `trust` and `resources_count`.

## Not yet

- The `database` and `instance` modes wait for managed database engines, and `copy` and `fork` for restores
  and forks.
- `monthly_budget_usd` is stored and checked, but not enforced until usage metering exists.
- The platform's sign-in in front of an untrusted preview's addresses waits for the edge to support it.
- Sleep is counted from the last deploy, not from the last request.
