---
title: "Resources"
description: "The typed resources a project holds per environment: apps, databases, volumes, jobs and Zero sites."
sidebar_position: 11
---

A **resource** is one thing a project runs or keeps in one [environment](/platform/environments): an app, a database, a volume, a job, an Ever Zero site. Each resource has a **kind**, a **name** unique in its environment, a **spec** (what you want), a **placement** (where it should run), and a **status** (what the target reports).

The same service in `production` and `staging` is two resources with the same name, one per environment, so sizes, placements and variables stay explicit per environment.

## Kinds

The kinds a platform holds are registered by its plugins; `GET /v1/resources/kinds` (or `ever-one resources kinds`) lists them. Every kind has a JSON Schema, and a spec that does not match it is refused.

| Kind | What it is | Notes |
|------|------------|-------|
| `app` | long-running processes from container images, with ports, routes, volumes and environment | Images may be tags; a release resolves them to digests. |
| `zero-site` | an Ever Zero site | Its releases name the renders [deployments](/platform/deployments) records. |
| `volume`, `job`, `database` | storage, scheduled commands, a managed database engine | Baseline definitions: stored and validated, but nothing runs them yet. |

A spec holds **references, never secret values**: `secrets` names a secret (`"TOKEN": "SHOP_TOKEN"`), `refs` names another resource's output (`"DATABASE_URL": "db.url"`).

The outputs other resources may reference: an `app` offers `host`, `url`, `internal_host`, `internal_url` and `port`; a `database` declares `url`, `host`, `port`, `user` and `password` (values arrive with managed databases). A resource's configuration (plain values, secrets and `${{ … }}` references) lives in its [variables](/platform/variables).

```json
{
  "image": "ghcr.io/acme/shop:1.4",
  "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080, "expose": "public" }] }],
  "routes": [{ "name": "web", "process": "web", "port": "http", "hosts": ["shop.example.com"] }],
  "secrets": { "TOKEN": "SHOP_TOKEN" }
}
```

## Ids

Every resource has an id `res_` followed by a ULID (`res_01JC…`), environments `env_…`, releases `rel_…`. The prefix says what the id is, and ids sort by creation time.

## Placement

A resource's `placement` names the [target](/platform/compute#targets) it runs on, with optional constraints: `{ "target": "tgt_…", "constraints": { "arch": "arm64" } }`. A resource created without one takes its environment's default placement. A placement is checked against the target registry and the workspace's placement policy when the resource is created, moved or cloned; the rules and their order are on the [Compute](/platform/compute#placing-a-resource) page. A placement that names a target the workspace cannot use, or that the target cannot run, is refused with `invalid-placement` and the rule that failed.

## Generations and status

- `generation` goes up by one with every change of the spec or the placement; labels do not count.
- `observed_generation` is the generation the target has converged to. While they differ, the resource is **converging**.
- `status.phase` is one of `pending-target`, `pending`, `deploying`, `running`, `degraded`, `failed`, `stopped`, `deleting`, with conditions. Only the platform's own programs write it, from what a target reports; no API call sets it. A new resource is `pending-target` until a compute target can run it. A [rollout](/platform/compute#rolling-a-release-out) sets `deploying` while it applies and waits, then `running`. `observed_generation` catches up with `generation` when the release that went live was cut from the spec as it stands; rolling an older release out again runs it, and the resource keeps converging until its newest spec is rolled out. A rollout that fails or is canceled leaves the phase of what still runs (`running`), or `failed` / `pending` when nothing ran before, and says what happened in the `Rollout` condition.

## Releases

A **release** (`rel_…`) is an immutable record of what one resource runs: its resolved workload (images by digest, commands, ports, routes; secrets only by reference), a hash of that workload, a hash of its configuration, and where it came from (commit, ref, build, the deployment that recorded it). A release can never be changed; retention keeps a resource's newest 50 releases and the one it currently runs. A resource shows the release it runs as `current_release_id`.

Releases are recorded for Ever Zero sites (one per ready deployment, see [deployments](/platform/deployments)) and cut by a [rollout](/platform/compute#rolling-a-release-out) from the resource's spec as it stands.

| Operation | REST | CLI |
|-----------|------|-----|
| list a resource's releases | `GET /v1/resources/{id}/releases` | `ever-one releases list res_…` |
| show one | `GET /v1/resources/releases/{id}` | `ever-one releases get rel_…` |
| plan a rollout (dry run) | `POST /v1/resources/{id}/plan` | `ever-one resources plan res_…` |
| roll out | `POST /v1/deployments/rollouts` | `ever-one resources rollout res_…` |

## Labels

Resources and environments carry `key=value` labels (the console calls them tags): keys match `[a-z][a-z0-9_.-]{0,62}`, values are at most 63 characters, at most 32 per object. Keys starting with `ever.` are set by the platform and cannot be written (a clone, for example, carries `ever.cloned-from`). Filter a list with a selector: `?labels=team=web,tier` matches resources labelled `team=web` that also have a `tier` label.

## Delete, restore, purge

- **Delete** makes a tombstone you can **restore** with the same id for 7 days.
- A resource with **`prevent_destroy`** refuses deletion (`409`, reason `prevent_destroy_set`) until someone with `resources:delete` clears the flag (audited). It is on by default for data-bearing kinds (databases, volumes) in protected environments.
- After the grace period the tombstone is **purged**: its definition is kept in an archive for 90 days, so it can be explained or rebuilt; the archive holds no secret value and no data. A data-bearing resource is destroyed only with an export or an explicit "no export" confirmation with its name typed again (`DELETE …?no_export=true&confirm=<name>`, `ever-one resources delete <id> --no-export --confirm <name>`; recorded in the audit log). Without the name the delete is refused (`400`, `confirm_name_required`), and with another one too (`confirm_name_mismatch`); neither answer says the name. A kind that holds no data needs no name. A resource that was placed on a target waits for the destroy program.
- A tombstone is not restored into an environment deleted since (`409`, `environment-deleted`). Once its project is deleted the restore finds no project (`404`); one already under way while the project is being deleted is refused (`409`, `project-deleted`).
- A [project](/platform/projects) or a custom [environment](/platform/environments) that still holds live resources is not deleted (`409`, `not-empty`, saying how many; a project's answer counts them by kind, for example `3 resources (2 app, 1 database)`, and never names them). Tombstones do not count. A resource being made at the moment its project or environment is being deleted is never left in a deleted one: the two wait for each other, so either the resource is made and the deletion counts it, or the deletion goes through and the resource is refused (`409`, `project-deleted` or `environment-deleted`).

### Orphaned resources (a read-only check)

Before that rule a project could be deleted while it held resources, and an environment could be deleted while a resource was being made in it. The rows of such resources stayed live. This query lists every live resource whose project or environment is gone. It only reads: it changes, moves and deletes nothing. Run it as the database's owner (it reads two plugins' schemas, which no plugin's own role may):

```sql
-- orphaned resources (spec 022 / H01, Q-H01-9): read-only
SELECT r.workspace_id, r.project_id, r.environment_id, r.id, r.kind, r.name,
       p.id IS NULL AS project_gone,
       (e.id IS NULL OR e.deleted_at IS NOT NULL) AS environment_gone
  FROM p_resources.resources r
  LEFT JOIN p_resources.environments e ON e.id = r.environment_id
  LEFT JOIN p_projects.projects p ON p.id = r.project_id
 WHERE r.deleted_at IS NULL
   AND (p.id IS NULL OR e.id IS NULL OR e.deleted_at IS NOT NULL)
 ORDER BY r.workspace_id, r.project_id, r.environment_id, r.name;
```

What to do with each row is open question Q-H01-9 of spec 022; the report does not repair anything.

## Clone

`POST /v1/resources/{id}/clone` creates a new resource with the same spec, placement and references in another environment or project. It never copies secret values (the spec only names them) or data; `"data": true` asks the kind's own copy program for the data.

## Config as code: import and export

A project's resources can be written as an **App manifest** (`ever-app.json`) and imported, or exported back into one. Schema version 2 of the manifest (`crates/plugins/apps/schema/ever-app.v2.schema.json`) is a strict superset of version 1: every version 1 manifest is a valid version 2 manifest. It adds images from any registry (with an optional pull secret, a secret reference), process groups, volumes, jobs, databases of any engine, a placement hint, environment values for custom environments, and catalog templates (`kind: "template"` with `inputs`).

```bash
ever-one resources import ever-app.json --project shop --plan   # what would change; writes nothing
ever-one resources import ever-app.json --project shop          # apply it
ever-one resources export --project shop > ever-app.json         # the manifest the resources describe
```

How a manifest maps onto resources, per environment (`dev` is `development`, `stage` is `staging`, `prod` is `production`, and a custom environment named in `env` is itself; environments the project lacks are created):

| Manifest | Resources |
|----------|-----------|
| `processes` (by `group`, default the manifest's `id`) | one `app` resource per group: images with the environment's tag, replicas, sizes, ports, probes from `health`, mounts, routes with the environment's host, `env` values (`all` then the environment's), `secrets.keys` as secret references |
| `volumes` | one `volume` resource each |
| `jobs` | one `job` resource each, in the named image role |
| `databases` (and version 1's `database`) | one `database` resource each |

**The plan is the import.** `--plan` (`"plan": true`) lists, per resource, `create`, `update` with the changed paths, or `unchanged`, the environments to create, and the resources imported from this manifest that it no longer declares. Without `--plan` the import applies exactly that list, and a second import of the same file changes nothing. Resources missing from the manifest are never deleted unless you add `--prune --yes`. On a Zero project the plan starts from the environments `ever.yml` names now.

An import needs `resources:write`; one that creates environments also needs `resources:environments`, and a prune that deletes also needs `resources:delete`, checked before anything is applied (a plan needs only `resources:write`). The assistant asks before it runs an import.

A version 2 manifest is not a secret store, as version 1 is not: a secret-looking variable name or value in `env` or a process's `env`, and a secret given inline on a process's `command` or `args` or a job's `command` (`--password=…`, a URL with a password), are refused, and the message never quotes the value.

Export writes the manifest back as it was imported, with each environment's current replica counts. Resources that were not imported from a manifest export as a minimal version 2 document (one process group per `app` resource).

| Operation | REST |
|-----------|------|
| import (or plan) | `POST /v1/resources/import` `{ "project", "manifest", "plan"?, "prune"?, "confirm"? }` |
| export | `GET /v1/resources/export?project=shop[&environment=…][&manifest=…]` |

## In the console

A project's **Resources** page lists its resources, filtered by environment or label selector, each with its kind, environment, phase, labels, whether the target is still converging on its newest generation, the target it runs on, and whether it is protected from deletion; it updates live. **Place** or **Move** picks its target, and **Plan and roll out** shows what a rollout would change before it starts one (see [Compute](/platform/compute#in-the-console)). The environment filter and the view are in the address (`?env=production`, `?view=deleted`), so a filtered list can be shared. A resource's id has a copy button.

The **Canvas** (next to Resources) draws one environment's resources as cards in columns (apps and sites, jobs, data, then anything else), each with its kind and phase, and the lines their specs state: an app **depends on** another resource (`depends_on`), **mounts** a volume (a process's `mounts`), or **reads** one (`refs`, such as `DATABASE_URL: db.url`). It draws nothing a spec does not say. A card opens a panel with what the resource points at, what points at it, and a link to its page; **As a list** goes back to the list. The environment is the header's (the canvas puts the one it draws in the address), and the canvas scrolls inside its frame on a small screen. It is read-only: saved layouts, groups and drawing a line to make a reference come later.

**Delete** asks you to type the resource's name before it does anything, says what a delete means (and, for a kind that holds data, that the data goes when the resource is purged), and shows the same action as a `ever-one` command. A resource with `prevent_destroy` has no Delete button. The **Deleted** view lists the project's deleted resources in their grace period, each with the date it was deleted and the date it is purged, and a **Restore** button.

**New resource** creates one from a form: a kind, an environment, a name and the few fields the kind needs. For an app that is an image, and optionally a port, a replica count and plain environment variables (`NAME=value` lines; a secret is referenced by name and never typed there). A job takes an image, a command and an optional cron schedule; a database an engine, a version and a size; a volume a size; any other kind its spec as JSON. The form shows the matching `ever-one resources create` command as you type. A kind that is stored but not provisioned yet says so. A new resource has no target: it shows **Waiting for a target** until you place it.

**Import a manifest** takes a `ever-app.json` dropped on it, chosen, or pasted. A JSON mistake is shown with its line and column before anything is sent. **Plan** shows the plan as a table: what is created, updated (with the changed fields), unchanged (folded unless you ask), or no longer in the file (kept: an import never deletes); **Apply the plan** writes it. The dialog shows the matching `ever-one resources import … --plan` command. **Export** downloads the project's resources as a manifest (`<project>.ever-app.json`, the same document `GET /v1/resources/export` returns). An empty list offers the first step three ways: a button, the command, and a link to this page.

### A resource's page

**Open** on a card goes to the resource's page at `/projects/<project>/env/<environment>/r/<name>`; the tab is the last segment (`…/r/web/settings`), so any view can be shared. `/r/<resource id>` is the permalink: it survives a rename and opens the same page. The header shows the name, environment, kind, phase, whether the target is converging, and the id with a copy button.

| Tab | Shows |
|---|---|
| Overview | the phase and what it means, the conditions with their reasons, where it runs, the current release, labels, creation and last change |
| Spec | the stored spec in a folding viewer, with a copy button |
| Releases | every release, newest first, the current one marked; **View** opens one with its workload, source and hashes |
| Operations | the newest long-running operation on this resource, step by step and live |
| Settings | labels (one `key=value` per line), where it runs (a target of the team, an optional pool), clone to this or another environment, protection from deletion, and delete with the typed name |

Other parts of the platform add tabs for the kinds they serve (logs, variables, volumes and so on); a tab you have no permission for is not shown.

The **Environments** page lists the built-in and custom environments, adds one (with a one-click `staging`), protects or unprotects one, sets its default placement (the target new resources of the environment take), and deletes an empty custom one after you type its name.

## API, CLI, assistant

Every operation is an action, reachable from the console, the REST API, `ever-one` (with `ONE_URL` and an `ONE_API_KEY`), MCP and the assistant.

| Operation | REST | CLI |
|-----------|------|-----|
| list | `GET /v1/resources?project=&environment=&kind=&labels=&deleted=` | `ever-one resources list --project shop` |
| show | `GET /v1/resources/{id}` | `ever-one resources get res_…` |
| create | `POST /v1/resources` | `ever-one resources create --project shop --env production --kind app web --spec '{"image":"ghcr.io/acme/shop:1.4"}'` |
| change | `PATCH /v1/resources/{id}` | `ever-one resources update res_… --spec @spec.json` |
| move | `POST /v1/resources/{id}/move` | `ever-one resources move res_… --placement '{"target":"…"}'` |
| clone | `POST /v1/resources/{id}/clone` | `ever-one resources clone res_… --to-env staging` |
| delete | `DELETE /v1/resources/{id}` | `ever-one resources delete res_…` |
| restore | `POST /v1/resources/{id}/restore` | `ever-one resources restore res_…` |
| import / plan | `POST /v1/resources/import` | `ever-one resources import ever-app.json --project shop [--plan]` |
| export | `GET /v1/resources/export?project=shop` | `ever-one resources export --project shop` |

Permissions: `resources:read` (members and viewers), `resources:write` (members), `resources:delete` and `resources:environments` (admins and owners).

Changes are live: every change is published on the workspace's `resources` topic, so open screens update without a reload.
