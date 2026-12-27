---
slug: /
title: "Ever One"
description: "The hosted home for your Ever Zero sites — teams, deployments, and managed execution on one-app.ever.co."
sidebar_position: 1
---

**Ever One™** is an all-in-one platform for your projects: teams, deployments, environments, servers, domains and observability. It is also the managed home for running [Ever Zero](https://zero.ever.co) sites in production. You bring an Ever Zero **data repo** — facts, never code — and Ever One gives it a team, a managed runtime, deployments, environments, observability, and billing.

:::note[Ever Zero vs. Ever One — framework and managed home, both open source]

[Ever Zero](https://zero.ever.co) (the framework, Apache-2.0) is what renders your site; you can self-host all of it with zero hosted dependency. Ever One (`one-app.ever.co`) is the optional managed home that removes the ops work — and it is **Apache-2.0 too**. These docs are **only** about Ever One. For the framework, the `0` CLI, plugins, and `ever.yml`, see **[zero-docs.ever.co](https://zero-docs.ever.co)**.

:::

## What Ever One adds

Ever One wraps the open-source `@ever-zero/plugin-ui` dashboard and adds the things a single self-hosted repo doesn't have:

- **[Teams & roles](/platform/teams)** — Organizations, members, and role-based access.
- **[Projects](/platform/projects)** — Link an Ever Zero repo to a hosted project; one repo, many environments.
- **[Deployments](/platform/deployments)** — Immutable preview + production deployments, instant rollback, custom domains.
- **[Managed execution](/platform/environments)** — Hosted server-side rendering and the AI Agent — metered, no infra to run.
- **[Billing](/billing)** — Time-only billing via Stripe: machine time by the minute, no seat fees, no markups.
- **[Observability](/platform/observability)** — Logs, tier mix, and provenance for every render.
- **[Notifications](/platform/notifications)** — A team's notices to Slack, email, chat, push, paging services and webhooks, with rules, quiet hours, digests and a delivery log.

## How it fits together

```mermaid
flowchart LR
    repo["Your Ever Zero data repo<br/>(facts, ever.yml)"]
    project["An Ever One project<br/>(team-owned)"]
    deploy["preview / production<br/>(managed runtime)"]
    repo -->|link| project
    project -->|deploy| deploy
```

- You keep teaching your site in its own repo — every fact and rule is a Git commit.
- A **Project**, owned by your **Team**, tracks that repo.
- A deploy ships an immutable deployment to the managed runtime, as a preview or straight to production; **Promote** makes a preview live.
- You do all of it in the dashboard, with the `ever-one` command line or through the [API](/api).
- The runtime serves at the cheapest [render tier](https://zero-docs.ever.co/concepts/render-tiers) — you're billed for the machine time it actually runs, by the minute.

See [Architecture](/architecture) for how the pieces and hosts fit together.

## Two command lines

These docs mention two programs. They are easy to mix up:

| You type | It is | Use it to |
|---|---|---|
| `ever-one …` | **Ever One's own CLI**, the one these docs use | work with a running Ever One: projects, environments, resources, variables, deployments. It reads the platform's address from `ONE_URL` and your API key from `ONE_API_KEY` |
| `0 …` | **the [Ever Zero](https://zero-docs.ever.co) framework's CLI** | teach, build and check a site inside its data repo. It can also [deploy that site to Ever One](/platform/deployments#deploying-an-ever-zero-site-with-the-0-cli) |

With the [Ever router](https://github.com/ever-co/cli) (`ever`) installed, `ever one …` and `ever 1 …` run `ever-one`, and `ever zero …` and `ever 0 …` run the Ever Zero CLI. In PowerShell use `ever 0 …` or `zero …`: a bare `0` is a number there.

## You never *need* Ever One

Ever Zero and Ever One are both open source, Apache-2.0. Your site renders and deploys without Ever One, to a container, a VM, or your own Kubernetes cluster. Ever One exists so you don't have to operate that yourself; you pay for the machine time, never the software. → [Self-hosting vs. hosted](/self-hosting) · [Open source](/open-source).

## Next step

- **[Get your first hosted site live](/quickstart)** — Sign in, create a team, link a repo, and deploy. The hosted service is in pre-release: please use it with care.
