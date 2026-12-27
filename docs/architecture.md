---
title: "Architecture"
description: "How Ever One relates to Ever Zero, where each host fits, and how the platform is built."
sidebar_position: 7
---

## Ever Zero and Ever One

Ever One™ is the platform half of a two-part system, and both halves are open source under Apache-2.0:

| | **Ever Zero** | **Ever One** |
|--|--|--|
| Role | the framework that renders your site | the hosted home: teams, deployments, managed runtime, billing |
| Source | [`ever-co/zero`](https://github.com/ever-co/zero) | [`ever-co/one`](https://github.com/ever-co/one) |
| Docs | [zero-docs.ever.co](https://zero-docs.ever.co) | these docs |

Ever Zero is the framework; Ever One is the optional managed home; both are Apache-2.0. Ever Zero renders and deploys without Ever One — to a container, a VM, or your own Kubernetes cluster — and Ever One wraps the open-source `@ever-zero/plugin-ui` dashboard and adds what a single self-hosted repo doesn't have. See [Self-hosting vs. hosted](/self-hosting).

## Hosts

| Host | What it is |
|------|------------|
| [one-app.ever.co](https://one-app.ever.co) | the Ever One dashboard — what users sign in to |
| [one-api.ever.co](https://one-api.ever.co) | the Ever One API — see the [API reference](/api) |
| [one-docs.ever.co](https://one-docs.ever.co) | these docs |
| [labs.ever.co/one](https://labs.ever.co/one) | the Ever One product page |
| [zero-docs.ever.co](https://zero-docs.ever.co) | the Ever Zero framework docs |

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
- A [project](/platform/projects), owned by your [team](/platform/teams), tracks that repo.
- A deploy ships an immutable [deployment](/platform/deployments) to the managed runtime, as a preview or straight to production; **Promote** makes a preview live.
- The dashboard, the `ever-one` CLI and the API do the same things. The Ever Zero framework has a CLI of its own, `0`: see [Two command lines](/#two-command-lines).
- The runtime serves at the cheapest [render tier](https://zero-docs.ever.co/concepts/render-tiers) — you're billed for the machine time it actually runs, by the minute.

Your Git data repo stays the source of truth: dashboard actions such as activating an [integration](/platform/integrations), attaching a [domain](/platform/domains), switching a [secrets backend](/platform/secrets) or selecting a [server sandbox](/platform/compute) land as reviewable commits in `ever.yml` or your project's `projects/<slug>.yml` registry entry. Where the platform keeps a Postgres mirror of a selection (the secrets backend and the server sandbox), Git is written first.

## Implementation

Ever One is built in the [`ever-co/one`](https://github.com/ever-co/one) repository:

- **Backend** — Rust, on tokio and axum: one `ever-one` binary serves the API and the web app and runs the worker, over PostgreSQL.
- **Frontend** — TypeScript and SolidJS, built with Vite, using shadcn-solid and Tailwind.
- **Plugins** — every capability is a plugin with its own migrations and schema, on both sides: a Rust crate under `crates/plugins/` and, where it has pages, a SolidJS package under `packages/plugins/`.

The repository is a Cargo workspace of crates plus TypeScript packages; its [specifications](https://github.com/ever-co/one/tree/develop/specs) describe each capability before it is built.
