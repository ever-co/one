---
title: "Ever Secrets"
description: "Choose the secrets backend for a project, set an org default, and manage values without ever storing a value in the control plane."
sidebar_position: 7
---

The **Ever Secrets** page in Ever One™ selects *where* a project's secret **values** live. Ever One itself never stores a value: the control plane records only the *selection* (which backend) and by-name *addressing* (project/config identifiers) — the actual secrets stay in the backend you choose.

:::note[Address-only, always]

The dashboard mirror and your Git registry hold a `secrets.provider` token and non-secret addressing only. Values never enter Postgres, never enter the registry, and are never revealed back in the UI (write-only backends report that limitation honestly rather than faking a value).

:::

Hosted resources (the apps and other resources of a project's environments) get their configuration from [variables](/platform/variables): plain values, secrets and references at workspace, project, environment and resource scope. A hosting secret's value is kept in the project's backend below, at the variable's own address; a resource can also read this page's project and team secrets by reference.

## Backends

- **Ever Secrets** (`ever`) — the creds-free, OSS-only default. A sealed local store; nothing to provision, so every new project works with zero cloud credentials.
- **GitHub** — a write-only sealed vault brokered through your connected GitHub account. You can set and list names, but a value can never be read back. Addressed by a **scope** (`repo` / `org` / `environment`) and, for the `environment` scope, a target **environment name**.
- **Doppler** — a full-CRUD vault addressed by `dopplerProject` / `dopplerConfig`.

Switching a backend rewrites the canonical `secrets.provider` fact in your project's `projects/<slug>.yml` registry entry (a reviewable commit) and mirrors the selection token into Postgres — Git first, so a failed canonical write never leaves a half-applied switch. Selecting a backend that isn't installed is refused up front; there is no silent fallback.

## Org default

On **Team → Secrets** you can set an org-wide default backend. A **newly created** project inherits that default into *both* stores at creation — the canonical `secrets.provider` fact in its registry entry and the Postgres selection mirror. With no org default set, the schema default `ever` stands. The posture table on the same page flags any project whose Postgres selection mirror disagrees with its addressing mirror (an internal-consistency check); reconciliation against the canonical Git file is deferred to Governance and not yet performed here.

## In an Ever Zero repo, with the `0` CLI

The backend selection and the values both live behind the same framework code your machine runs, so the Ever Zero CLI, `0` ([which is which](/#two-command-lines)), does the same over the same Git data. Ever One's own `ever-one secrets` is for something else: it binds [external secret managers](/platform/variables) to the workspace.

```bash
0 config --set secrets.provider=github     # switch a project's secrets backend (writes ever.yml)
0 env ls [--env <e>]                        # list env-var references + names (never values)
0 env add <NAME> <secret-ref> [--env <e>]   # add a by-name reference in the selected backend
0 env update <NAME> <secret-ref> [--env <e>]# replace a reference
0 env rm <NAME> [--env <e>]                 # remove a name
0 env pull --resolve                        # resolve references to values through the provider (gitignored)
0 ui                                        # render this exact Ever Secrets view locally
```

Cancelling the hosted platform leaves your `secrets.provider` selection and every value in your chosen backend intact — the dashboard is a convenience, never where your secrets live.
