---
title: "Projects"
description: "Link an Ever Zero data repo to a hosted project you deploy and manage."
sidebar_position: 2
---

A **Project** is the hosted unit you deploy and manage on Ever One™. It connects one Ever Zero **data repo** to the platform: a project belongs to a [team](/platform/teams), has its own [environments](/platform/environments) and [deployments](/platform/deployments), and is where you set domains, secrets, and usage.

## Create & link

Choose **New project → Ever Zero site** in the dashboard, or use the `ever-one` CLI:

```bash
ever-one call projects.import '{"repo_url":"https://github.com/acme/my-site"}'   # a project for a data repo you have
ever-one call projects.create '{"name":"my-site"}'                               # a project with a new data repo
ever-one call projects.list                                                      # your team's projects
```

### Linking from an Ever Zero repo, with the `0` CLI

The Ever Zero framework's CLI, `0` ([which is which](/#two-command-lines)), works inside the data repo. Link the repo so its commands act on the hosted project:

```bash
0 login                      # authenticate the CLI to one-app.ever.co
0 link --project <id>        # bind this repo to an existing hosted project
```

`0 link` writes the `link:` binding into `ever.yml` so subsequent `0 deploy`, `0 env`, `0 logs`, and `0 inspect` target that project — it binds to an **existing** project, it does not create one. Create the project first, as above, then bind your repo to it.

:::note

One repo ↔ one project. A project can have **many environments** (preview deployments + production), but it tracks a single data repo as its source of truth.

:::

## App projects

A project can also be an **app project**: no data repo, for hosting any application. In the console, **New project** asks which kind you want: **App project** needs only a name (no Git host has to be connected) and opens the new project's Resources page; **Ever Zero site** is the repository form. From the API or the CLI, create one with `"kind": "app"` (`POST /v1/projects {"name": "shop", "kind": "app"}`, or `ever-one call projects.create '{"name":"shop","kind":"app"}'`). It gets the same three built-in [environments](/platform/environments), and its [resources](/platform/resources) name their own sources (container images). Zero-only views, such as the data-repo watch, do not apply to it. It has no entry in the team's `ever-workspace` registry (a registry sync passes over it) and cannot be re-pointed at a repository.

An app project's page in the console is its overview: cards from the parts of the platform it uses (its resources per environment with how many run, fail or wait for a target; its domains), **New resource**, its visibility, and **Delete project** after you type its slug (refused while it still has resources).

## What a project tracks

| Aspect | Where it lives |
|--------|----------------|
| Source of truth | your Git **data repo** (facts, `ever.yml`) |
| Render config | `ever.yml` in the repo — selection by token |
| Secrets | referenced **by name**, stored per [environment](/platform/environments) |
| Deployments | immutable artifacts, preview + production |
| Domains | custom domains attached to the production deployment |
| Usage | server-execution-seconds + AI tokens, metered to the team |

Ever One reads `ever.yml` and the `ever-workspace` registry's files as plain YAML: one document of
at most 256 KiB, nested at most 128 levels, with at most 50,000 nodes and 4 MiB of text once its
tags are spelled out (`%TAG`), each key written once per mapping, and no anchor (`&name`) or alias
(`*name`): write each value out in full. A file past one of these is refused with the rule it
passes and what to change.

## The dashboard

The project dashboard wraps the open-source `@ever-zero/plugin-ui` and adds the hosted views: deployments list, environment + secret management, domains, logs, and usage. The `ever-one` CLI, the API and, in a linked data repo, the `0` CLI act on the same project.

## Unlink / delete

Remove the local binding by deleting the `link:` block from your `ever.yml` (the repo is untouched — it's just a binding). Deleting the project itself is a dashboard action and removes its deployments and environments; the data repo, being your Git repo, is never deleted by Ever One.

A project that still holds live [resources](/platform/resources) is not deleted: the answer is `409` with the reason `not-empty` and how many it holds of each kind (for example "not-empty: `shop` still holds 3 resources (2 app, 1 database); delete them first"), never their names. Delete them first; tombstones do not count, and none can be restored into the deleted project. An Ever Zero project that was deployed holds a `zero-site` resource for each environment it was deployed to (the platform made it to record the releases): delete those too. An `adopted` resource (something [discovery](/platform/discovery) adopted, which runs outside Ever One's deploys) cannot be deleted through the resources API (`409 managed-elsewhere`): release its adoption instead (`discovery.release`, `ever-one release <adoption>`, or **Release** under Discovered → Adopted), which takes it out of the project. The same answer comes from the console, the API (`DELETE /v1/projects/{slug}?confirm={slug}`), `ever-one call projects.delete` and the assistant.
