---
title: "Deployments"
description: "Immutable preview and production deployments, a resource's deployment pipeline, rollback, promotion, approvals, deploy hooks and custom domains."
sidebar_position: 3
---

A **deployment** on Ever One™ is an immutable build of your project's data repo served by the managed runtime. Every deploy produces a new one; production points at whichever deployment you've promoted.

## Preview vs. production

```bash
ever-one deploy --project my-site --env preview           # build and serve a PREVIEW deployment
ever-one deploy --project my-site                         # build and serve PRODUCTION (the default environment)
ever-one deployments list --project my-site               # the project's deployments, newest first
ever-one call deployments.promote '{"id":"dpl_…"}'        # serve an earlier deployment in production
```

`--ref` deploys a branch, tag or commit, and `--wait` or `--follow` waits for the end. These commands are Ever One's own CLI. If you work inside an Ever Zero repo, its `0` CLI can do the same: see [Deploying an Ever Zero site with the `0` CLI](#deploying-an-ever-zero-site-with-the-0-cli).

- **Preview** deployments get a unique URL and are perfect for review — share one before it goes live.
- **Production** is the deployment your custom domain resolves to.

Because deployments are immutable, promoting is just re-pointing — fast and safe.

A project's **Deployments** page in the console has the same **Promote to production** and **Roll back**.

## Rollback

```bash
ever-one call deployments.rollback '{"project":"my-site"}'                 # production back to the previous deployment
ever-one call deployments.rollback '{"project":"my-site","to":"dpl_…"}'    # or to a specific one
```

(`ever-one rollback` and `ever-one promote` take a resource: see [Deploying a resource](#deploying-a-resource).)

Rollback is instant precisely because nothing is rebuilt — the prior artifact still exists. Combined with the framework's reversible Git history, you can recover both *what the site says* (revert a commit) and *which build serves it* (rollback a deployment).

## Releases

Every deployment that becomes ready is also recorded as a **release** (`rel_…`) of the environment's `site` [resource](/platform/resources): an immutable record naming the render it serves, the commit and ref it was built from, and the deployment. The deployment's JSON carries its `releaseId`. A release never changes once written. Going live, promoting and rolling back move which release the site currently runs; none of them creates a release or rebuilds anything.

```bash
ever-one releases list res_…     # a resource's releases, newest first, the current one marked
ever-one releases get rel_…      # one release
```

The same list is `GET /v1/resources/{id}/releases`, one release `GET /v1/resources/releases/{id}`. The newest 50 releases of each resource, and the one it runs now, are kept; older ones are pruned daily.

## Deploying a resource

A [resource](/platform/resources) placed on a compute target (an app, a worker, a job) is deployed by its **pipeline**: one durable program per deployment that takes a source to a running, verified release. Each deployment is a row in the same list as a site's (`GET /v1/deployments?resource=res_…`, or `GET /v1/deployments/resources/{id}`). The row carries its `resourceId`, the `releaseId` it rolls out, what started it (`trigger`), the steps it went through (`phases`, each with when it began) and its `notes`. A rollout publishes no URL of its own, so its `provisioning.status` is `not-applicable`: the resource's routes carry its addresses.

### The steps

| Step | What happens |
|---|---|
| `admit` | The billing gate, the environment's deploy windows and the resource's queue policy. |
| `source` | The commit, upload or image digest to deploy (the bound branch's head when none is named). |
| `build` | Builds that commit. Skipped for an image, reused when the same inputs were built before. The deployment ends `skipped` when nothing it watches changed. |
| `release` | An immutable release: the images by digest and the resolved configuration. |
| `artefacts` | Signature verification where the environment requires it, and the registered artefact checks. |
| `approve` | Waits for the approvals the environment asks for (see [Approvals](#approvals)). |
| `pre_deploy` | Release commands with `phase: pre`, such as a migration, on the new release while the old one serves. |
| `rollout` | The switch to the new release on the target, with the resource's rollout policy. |
| `verify` | The verification window and smoke checks (see [Verification](#verification-and-automatic-rollback)). |
| `post_deploy` | Release commands with `phase: post`. |
| `finish` | The resource's pointer moves to the release; the deployment ends `ready`. |

A deployment's status follows the steps: `queued`, `building`, `releasing`, `waiting_approval` and `deploying`. It ends as one of `ready`, `unknown`, `error` (with a `message`), `rejected`, `rolled_back`, `canceled`, `superseded` or `skipped`, and an ended status never changes again. `unknown` means the release was delivered but nothing watches it run: a GitOps target with no observer merged its change request. The release is live, the `message` says how it was delivered (`delivered (merged <sha>)`), and no `succeeded` event is sent.

### What starts one

- **A push or a tag** on the resource's bound branch, or **a new image** in its tracked repository, when `deploy.auto` is on (the default once a branch is bound).
- **A configuration change** when the resource's drift policy is `redeploy` or `restart`.
- **By hand or from the API:** `deployments.deploy { resource, commit | ref | image, force_rebuild, no_cache, outside_window, note }`. `deployments.deploy_environment { environment, resources? }` deploys every resource of an environment that has a new commit or drifted, in `depends_on` order. When no resource of the group declares `depends_on`, the order comes from their `refs`: a resource whose variables name another resource's output (`"DATABASE_URL": "db.url"`) deploys after that resource, also when the path runs through a resource outside the group. Resources whose references form a cycle deploy in parallel, and the answer lists each cycle in `cycles`; `ordered_by` says which order was used.
- **A [deploy hook](#deploy-hooks)** called by a CI job.

`restart`, `stop` and `start` act on the current release without making a new one. A restart is a rolling restart. A stop takes every process to 0 replicas and keeps the release and the routes.

### Queue, concurrency and windows

One pipeline runs at a time per resource. A newer deployment never interrupts a running rollout; it waits for it to finish.

- `deploy.queue: supersede` is the default, and always applies to previews. A new deployment ends every older one of the resource that has not reached `approve` as `superseded`. An older one that is building is canceled too, unless `deploy.cancel_building` is false (the default on protected environments).
- `deploy.queue: all` keeps every deployment in order, up to 20 waiting (the 21st is refused with `429`).
- Resources deploy independently, and previews never wait for production. A group deploy runs at most 5 pipelines of one environment at once.
- An environment's **deploy windows** hold automatic deployments in `queued` ("window opens at …") until a window opens. A deploy by hand outside a window needs `outside_window: true` and is audited. Rollbacks, restarts and stops are never held.
- A pipeline that stopped without ending (its program gone) holds the queue. Once nothing is running, `POST /v1/deployments/resources/{id}/release-lock` frees it.

### Release commands

A resource's spec can declare `deploy.release_commands[]`:

```yaml
deploy:
  release_commands:
    - name: migrate
      phase: pre               # pre | post
      when: every              # every | first
      process: web             # its image and configuration
      command: ["bin/migrate"]
      env: {}
      timeout_seconds: 600     # at most 3600
      on_failure: fail         # fail | continue (post only)
```

Each runs as a one-shot process of the **new** release on the resource's target, with that process's image and configuration. Its logs go to the resource's logs.

- A failing `pre` command ends the deployment `error` (`release_command_failed: <name>`) before any replica changes.
- A failing `post` command rolls back with `on_failure: fail`, or is recorded in the deployment's notes with `continue`.
- `pre` commands run while the old release serves, so a migration must work with both releases. A rollback never reverts a migration.

`deploy.snapshot { before, volumes, database }` is off by default. It takes a snapshot of the resource's volumes, and of the database its connection variables name, before the `pre` commands. A deployment that asks for a snapshot and gets none fails before the target is touched.

### Verification and automatic rollback

`deploy.rollout` sets the strategy:

| Setting | Default |
|---|---|
| `strategy` | `rolling` (or `recreate`) |
| `max_surge` | 1 |
| `max_unavailable` | 0 |
| `min_ready_seconds` | 0 |
| `timeout_seconds` | 600 |
| `verify_seconds` | 60 (0 to 1800) |
| `smoke` | none (up to 5 checks) |
| `auto_rollback` | true |
| `gate` | none (a process name) |

- A rollout that times out or never gets ready changes nothing: the old replicas keep serving, and the deployment ends `error`.
- `gate` names a process that rolls out first, such as a stack's migration or its database. The other processes keep what they ran until the gate is ready on the new release, then roll out. A gate that fails, or is not ready within `timeout_seconds`, fails the deployment before any other process moves, and the previous release comes back. Each of the two waves has its own `timeout_seconds`. A restart, a stop or start, and an automatic rollback have no gate. A gate that names no process of the resource is refused when the release is cut.
- For `verify_seconds` after the switch, the pipeline checks the new release every 2 s. It fails when a process crash-loops, restarts more than twice, or has fewer ready replicas than it should for more than 15 s in a row.
- Smoke checks `{ path, route | port, expect_status (200), expect_body, via: internal | public, timeout_seconds (10) }` run at the start and every 15 s. Each must pass at least once and never fail twice in a row.
- A failed verification rolls back to the previous release automatically, with no build and no release commands. The rollback is a child deployment with `trigger: auto-rollback`, and the original ends `rolled_back`.
- An automatic rollback never starts another one. If it fails, the operation waits for a person and says `deployment.rollback_failed`.
- A delivered release (a GitOps target with no observer) is not verified, because nothing reports its replicas, so no verification rolls it back. While its change request waits for someone to merge it, the deployment stays `deploying` for up to 24 hours (the rollout's own limit). The readiness timeout starts only once the change request is merged.

### Rollback, promote and diff

**Roll back** (`deployments.rollback { resource, to, keep_config, run_release_commands, with_data }`) goes back to an earlier release, by default the one that served before. That release brings its own images and its own pinned configuration.

- `keep_config: true` makes a new release from the old images and today's configuration.
- `with_data: true` also restores the snapshots taken before the deployment it undoes, each restore preceded by its own safety snapshot.
- Any release the resource keeps (the newest 50 and the current one) can be the target.

**Promote** (`deployments.promote { resource, to_environment, release }`) runs the same images in the same-named resource of another environment, with that environment's own configuration, placement and approvals. It is refused when:

- that resource is missing;
- the target environment does not accept releases from this one;
- the target is a GitOps target.

**Diff** (`GET /v1/deployments/releases/{a}/diff?to={b}`) lists what changed per process (image, variables, other fields), and the routes, volumes and jobs added, removed or changed. A secret shows as "changed" with its version numbers only, never a value.

### Approvals

When the environment asks for approvals, a deployment waits in `waiting_approval`.

- It goes on once enough people who hold `deployments:approve` say yes (`POST /v1/deployments/{id}/approve`, with an optional `comment`).
- One no (`/reject`) ends it `rejected`.
- The person who asked for the deployment cannot approve it, and each person decides once.
- A wait with no decision ends `canceled` after its timeout (72 h by default).

With no approval rule, nothing waits.

### Cancel

`POST /v1/deployments/{id}/cancel` stops a deployment at its next step.

- Before the rollout, it ends the pipeline: the build is canceled and a running release command is stopped.
- During the rollout or the verification, it rolls back to the previous release and ends `canceled`.

### Deploy hooks

A deploy hook is a URL a CI job calls to deploy a project's resources: the placed resources of one environment, or a list of resources. Create one on the project's **Deploy hooks** page, with `ever-one hooks create`, or with `POST /v1/deployments/deploy-hooks?project=<slug>`.

Its token and signing secret are shown **once**. Ever One keeps a hash of the token and the secret sealed, so a lost one is rotated: `/rotate` replaces both at once.

```bash
curl -X POST "https://<your-installation>/v1/hooks/deploy/dhk_…" \
  -H "Authorization: Bearer odh_…" \
  -H "content-type: application/json" \
  -d '{"commit": "9fceb02"}'
```

- **No secret goes in the URL.** A call proves itself one of two ways, within five minutes:
  - `Authorization: Bearer odh_…`;
  - `X-Ever-Timestamp` and `X-Ever-Signature-256: sha256=<HMAC-SHA256(secret, timestamp + "." + body)>`.

  A query string is never read.
- The JSON body takes only the parameters the hook allows:
  - `ref`;
  - `commit`;
  - `image` (of the resource's own repository);
  - `preview_ref`;
  - `cancel_previous` (`none`, `queued` or `building`).

  The answer is `202` with the deployment ids.
- Each hook takes 30 calls a minute. Ten failed proofs a minute from one address block that address for 15 minutes (`429`). A revoked or unknown hook answers `404`.

### Events

Each deployment of a resource says what happened on the realtime topic `deployments:<workspace>`:

- `deployment.queued`, `started`, `succeeded` and `failed`;
- `waiting_approval`, `approved` and `rejected`;
- `rolled_back` and `rollback_failed`;
- `canceled`, `superseded` and `skipped`.

Each carries exactly `id`, `resource_id`, `project_id`, `environment_id`, `release_id`, `status`, `trigger`, `phase`, `commit_short` and `at`, never a reason, a note or an input.

### From the console, the CLI, the API and MCP

| To | Console | CLI | REST |
|---|---|---|---|
| Deploy | the resource's page | `ever-one deploy <resource> [--commit, --image or --release] [--wait]` | `POST /v1/deployments/resources/{id}` |
| Deploy an environment | — | — | `POST /v1/deployments/environments/{id}/deploy` |
| See the history | the resource's **Deployments** tab | `ever-one deployments list --resource <id>` | `GET /v1/deployments/resources/{id}` |
| Follow one | the deployment's page (steps, notes, what changed) | `ever-one deployments get <id>`, `ever-one deployments logs <id>` | `GET /v1/deployments/{id}` |
| Approve or reject | the deployment's page | `ever-one deployments approve <id>`, `ever-one deployments reject <id>` | `POST /v1/deployments/{id}/approve`, `…/reject` |
| Cancel | the deployment's page | `ever-one deployments cancel <id>` | `POST /v1/deployments/{id}/cancel` |
| Roll back | the **Deployments** tab | `ever-one rollback <resource> [--to rel_…]` | `POST /v1/deployments/resources/{id}/rollback` |
| Promote | the tab, or the deployment's page | `ever-one promote <resource> --to <env>` | `POST /v1/deployments/resources/{id}/promote` |
| Compare releases | the deployment's page | `ever-one releases diff <a> <b>` | `GET /v1/deployments/releases/{a}/diff?to={b}` |
| Restart, stop, start | — | `ever-one restart <resource>`, `stop`, `start` | `POST /v1/deployments/resources/{id}/restart`, `…/stop`, `…/start` |
| Deploy hooks | the project's **Deploy hooks** page | `ever-one hooks create`, `list`, `revoke`, `rotate` | `/v1/deployments/deploy-hooks` |

`--wait` and `--follow` exit 0 only when the deployment ends `ready`. Every action is also an MCP tool (`deployments.deploy`, `deployments.rollback`, …), and `/v1/openapi.json` describes every route.

### Permissions

| Permission | Allows |
|---|---|
| `deployments:read` | the history, a deployment, a diff, the list of hooks |
| `deployments:create` | deploying a resource or an environment |
| `deployments:write` | rollback, promote, restart, stop, start, cancel, freeing a stuck queue |
| `deployments:approve` | approving and rejecting |
| `deployments:manage` | creating, rotating and revoking deploy hooks |

A separate `deployments:deploy` permission is planned for once the platform lets `create` and `write` imply it, so that no member or key loses anything when it arrives.

### A rollout without a pipeline

`POST /v1/deployments/rollouts` with `{ "resource": "res_…" }` still rolls a release out directly, without a build, approvals or verification. To go back, roll an earlier release out again (`{ "resource": "res_…", "release": "rel_…" }`). How a rollout proceeds, queues, cancels and moves between targets is on the [Compute](/platform/compute#rolling-a-release-out) page.

## Servers

A resource placed on a [server](/platform/compute) runs as containers that the server's node agent starts, watches and replaces. The agent acts only on what Ever One created, and every such container, network and volume is labelled `ever.managed=true`. Your other containers on the same host are reported on its page and never touched.

**Stacks from a Compose file.** A Compose file imports as one `stack` resource, one process per service:

```bash
ever-one resources import docker-compose.yml --project shop --plan   # the plan and its report
ever-one resources import docker-compose.yml --project shop --env staging
```

The import maps images, commands, environment, ports (reachable inside the environment), named volumes, health checks that call the process over HTTP, start order (`depends_on`), limits, replicas and restart policy. Anything it cannot map is listed in the plan's report, never dropped silently: a service that only builds from source, host paths, published host ports, interpolated values, and so on. A port written with a variable and a default (`"${WEB_PORT:-8080}:8080"`) imports with the default, as Compose publishes it when the variable is unset, and the report says so. With no default (`"${WEB_PORT}:8080"`) or a required one (`:?`), only the container port the file writes imports (8080, reachable inside the environment, as Compose runs it on a host port of its choosing), and the report names the entry. A container port written with a variable (`"8080:${PORT}"`) imports no port. A long-form port whose only variable is outside its ports and its host address (its `name`) imports as a port written without a variable does, and the report names the entry. Without `--env` the stack goes to `production`. The console's import dialog takes the same file.

**Processes.** A resource's **Processes** tab reads its target live. For each process it shows the replicas asked for and ready, the restarts, how it last ended (`exit 137 (oom-killed)`), where it stands, its health and the limits of the current release. The same data is at `GET /v1/resources/{id}/processes`.

**Containers.** A server's page has a **Containers** section, read live from its agent (`GET /v1/compute/servers/{id}/inventory`). It shows:

- One's containers, with the resource and process each runs;
- the host's other containers;
- every image the host holds, with its size, the containers that use it, and whether it is One's or kept;
- the volumes and networks.

The agent prunes only One's images that nothing keeps: the current and previous releases' images, and anything a running process uses, are kept.

**Images pulled ahead.** Once a deployment has cut a new release, the server starts pulling its images. The pull runs while the deployment waits for its checks, approvals, snapshots and `pre` commands, so the rollout does not wait on it. Images are pulled by digest, with the same short-lived registry credential a rollout uses. An image pulled ahead is kept through a prune for a day even if it is never deployed. A pull that cannot start (the agent is offline, for example) adds a note to the deployment, and the rollout pulls as before. A rollback pulls nothing ahead: its images are among those the server keeps.

**Secrets on a server.** A process's secret variables and secret files reach its containers just in time. The server keeps only references to the release; its agent asks Ever One for each value when it starts a replica, and Ever One answers only for a release of a resource that runs on that server. Values stay in the agent's memory and are never written to the server's disk; files, secret or plain, are written to a memory-backed directory (`/run/ever-one/secrets`) and mounted read-only with the mode and owner you set. A secret reaches a server only through a rollout of a release, which pins where each value lives.

**Exporting a stack.** What a server runs for a resource exports as a `compose.yaml` that plain engine tools can run elsewhere. It is written so that it reads back to the same services. Compose is an import and export format here, never the runtime.

## Custom domains

Attach your own domain to the production deployment:

```bash
ever-one call domains.add '{"name":"example.com"}'                             # add it, get the DNS record to publish
ever-one call domains.verify '{"name":"example.com"}'                          # check the record
ever-one call domains.attach '{"name":"example.com","projects":["my-site"]}'   # attach the verified name
ever-one call domains.list                                                     # the domains and their status
```

You bring a domain you already own, prove ownership via DNS, then attach the verified name to projects. The [Domains](/platform/domains) page has the same steps. Ever Zero serves [stable, crawlable URLs](https://zero-docs.ever.co/concepts/the-constitution) — a page's address doesn't change because its render did.

## In the dashboard

The hosted **Deployments** view lists every deployment for a project with more than the CLI shows:

- **Environment filter** — narrow the list to preview, production, or all deployments.
- **Currently serving** — a banner marks the deployment production resolves to right now, and a *rolled back* badge flags a deployment that was rolled back from.
- **Two-axis status** — build status and URL status are separate badges: a deployment can be `ready` (built) while its URL is still `pending` with a reason, so a not-yet-live URL is shown honestly rather than as a false green.
- **Per-deployment log tail** — open a deployment to tail its render + server logs.

## Inspecting a deployment

```bash
ever-one deployments get dpl_…    # its status, what started it and its last step
ever-one deployments logs dpl_…   # its steps, notes and message
```

Render and server logs are under **Project → Logs** ([Observability](/platform/observability)).

## Deploying an Ever Zero site with the `0` CLI

`0` is the command line of [Ever Zero](https://zero-docs.ever.co), the framework that renders these sites. It is not Ever One's CLI ([which is which](/#two-command-lines)), but in a data repo linked to an Ever One project it deploys the site here. In PowerShell type `zero …` or `ever 0 …` instead of `0 …`.

```bash
0 login                  # authenticate against one-app.ever.co
0 link --project <id>    # bind this repo to an existing Ever One project

0 deploy                 # a PREVIEW deployment → returns a unique URL
0 deploy --prod          # PRODUCTION
0 promote <id>           # serve an earlier deployment in production
0 rollback [id]          # back to the previous deployment, or to a specific one

0 domains add example.com                  # add a domain, get the DNS record to publish
0 domains ls                               # list domains + status
0 alias <deployment> staging.example.com   # attach a preview/custom URL to any deployment

0 inspect <deployment>   # render config, route table, tier mix, resolved providers
0 logs                   # stream render + server logs
0 why <url>              # the facts, skills, and data source behind a given render
```

`0 alias`, `0 inspect`, `0 logs` and `0 why` have no `ever-one` equivalent. `0 inspect` shows the [render-tier](https://zero-docs.ever.co/concepts/render-tiers) mix — how much traffic is served prebaked/cached vs. synthesized — which is also what drives your [usage](/billing).
