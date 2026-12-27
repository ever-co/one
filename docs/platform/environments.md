---
title: "Environments & Secrets"
description: "Per-environment configuration and secret references for a hosted project."
sidebar_position: 5
---

An Ever One™ project has **environments**, each with its own secret references, [resources](/platform/resources) and per-environment model scoping. This lets a preview deployment use a test model key while production uses the real one, without touching your data repo.

## Built-in and custom environments

Every project has three built-in environments, created with the project: **production** (protected by default), **preview** (one environment serving many refs) and **development**. You can add custom ones, such as `staging` or `qa`:

- a custom name matches `[a-z][a-z0-9-]{0,30}` and is not a built-in name or `branches`; a name already used in the project is refused (`409`);
- built-in environments cannot be deleted; a custom one can, once it holds no live resources (`409`, `not-empty`, otherwise; a resource being made in it at that moment is counted, or refused with `environment-deleted` if the deletion went first);
- each environment has an id (`env_…`), a **protected** flag, an optional **default placement** for new resources, and labels. A default placement is checked like a resource's own: it must name a [target](/platform/compute#placing-a-resource) the workspace may use and its placement policy allows.

On a **Ever Zero project** your `ever.yml` stays the source of truth: its `environments:` keys are mirrored as custom environments, and creating or deleting one from Ever One commits the change to `ever.yml` first, as you (a read-merge commit that keeps every other key). If that commit fails, nothing is created. An **app project** (one without a data repo) keeps its environments in Ever One.

| Operation | REST | CLI |
|-----------|------|-----|
| list | `GET /v1/resources/environments?project=shop` | `ever-one env list --project shop` |
| create | `POST /v1/resources/environments` | `ever-one env create --project shop staging` |
| change | `PATCH /v1/resources/environments/{id}` | |
| delete | `DELETE /v1/resources/environments/{id}` | `ever-one env delete env_…` |

Creating, changing and deleting environments needs `resources:environments` (admins and owners). In the console, a project's **Environments** page does the same.

The page shows each environment as a card: its kind, whether it is protected, how many resources it holds and how many of them run, fail or wait for a target, where its definition lives (`ever.yml` or Ever One), where new resources run by default, its labels and id, a link to its resources, and Protect / Unprotect and Delete (custom environments only, after you type the name). **Compare environments** puts two of them side by side: the resources only one of them has, and, for those in both, a different image or replica count (**Show identical** lists the rest too).

## Secrets are referenced by name

Ever Zero never stores secret **values** in your repo (Constitution [Principle 9](https://zero-docs.ever.co/concepts/the-constitution)). `ever.yml` references a secret by **name**; the actual value lives in your chosen [secrets backend](#secrets-backends) and is resolved at render time.

In the dashboard, manage these under **Project → Secrets** (the *Ever Secrets* page). Values are write-only — you can set or replace them in the chosen backend, but they are never displayed back.

### Setting references with the `0` CLI

In an Ever Zero repo, the framework's CLI, `0` ([which is which](/#two-command-lines)), manages the *references*. `0 env` takes the env-var name plus the by-name secret reference, never a raw value. It is not `ever-one env`, which manages the environments themselves.

```bash
0 env add AI_GATEWAY_API_KEY prod-gateway-key --env production   # bind the var to a by-name secret reference
0 env add AI_GATEWAY_API_KEY test-gateway-key --env preview       # a different reference for preview
0 env ls                                                          # list references (names + scopes, never values)
0 env rm AI_GATEWAY_API_KEY --env preview                        # remove one
```

Both positionals are required for `add`/`update`: the env-var **name** and the **secret reference by name**.

:::note

With **no** model key, the framework's deterministic offline provider renders a valid site. Add `AI_GATEWAY_API_KEY` (or another granted secret handle) to activate the live model path. Force a mode with `EVER_AGENT_OFFLINE`.

:::

## Common secrets

| Name | Used for |
|------|----------|
| `AI_GATEWAY_API_KEY` | the live model path (AI SDK + AI Gateway) |
| `OPENAI_API_KEY` | a direct OpenAI provider/embedder |
| provider-specific keys | any plugin that declares a secret in its manifest |

A plugin only ever receives the secrets it **declared in its manifest** — least privilege, granted by name.

## Secrets backends

Where a project's secret **values** actually live is a per-project choice (feature 031) — Ever One never stores the value itself, only the *selection* and by-name addressing. Pick a backend on the project's **Secrets** page:

| Backend | Behavior |
|---------|----------|
| **Ever Secrets** | the OSS default — a sealed local store, nothing to provision |
| **GitHub** | your connected repo's secrets; write-only (set + list names, values are never read back) |
| **Doppler** | a full-CRUD vault addressed by project/config |

The selection is recorded in `ever.yml` (a reviewable commit) and mirrored into Postgres; `set`/`list` are proxied to the chosen backend, so the platform never holds a value. See the [Ever Secrets](/platform/secrets) page for backend addressing details.

:::note[Org-wide posture]

**Team → Secrets** (`/team/secrets`) shows every project's selected backend and its non-secret bindings across the whole org, and flags any project whose `ever.yml` selection and its Postgres mirror diverge. It never displays a secret value.

:::

## Per-environment model scoping

The model an environment uses is declared in `ever.yml`'s env block (the Ever Zero CLI shows it with `0 env ls`), so preview and production can run different tiers or models without a code fork. Edit it in `ever.yml` (or with the Ever Zero CLI's `0 config`; no `0 env` verb sets a model). The per-environment selection resolves from the declarative config (`resolveModelFor`); the data repo is identical across environments.
