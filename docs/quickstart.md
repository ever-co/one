---
title: "Quickstart"
description: "Go from an Ever Zero data repo to a live hosted site on one-app.ever.co."
sidebar_position: 2
---

This guide takes you from nothing to a **production deployment** on Ever One™. It assumes you have an Ever Zero data repo (or will create one in step 2). New to the framework itself? Start at [zero-docs.ever.co](https://zero-docs.ever.co).

Start with [Your first app](/app-releases#your-first-app) or [install a signed release directly from GitHub](/app-releases#install-from-a-github-url).

## Prerequisites

- An **account on one-app.ever.co** — sign in at [one-app.ever.co](https://one-app.ever.co).
- **`ever-one`** — Ever One's own command line. It is optional: every step below can also be done in the dashboard.
- **Git** — your data repo is a Git repo.

:::note[The npm packages are placeholders for now]

`ever-one-cli` (Ever One's command line), `ever-zero-cli` (the Ever Zero command line, `0`) and `create-ever-zero` (the Ever Zero starter) hold their names on npm, but have no working release yet. Until they do, `ever-one` is the program you get by [building Ever One from its repository](/contributing), and the dashboard needs nothing installed.

:::

## Steps

1. **Sign in and create a team**

   Open [one-app.ever.co](https://one-app.ever.co) and sign in. On first sign-in you'll create (or join) a **Team** — the organization that owns your projects and billing. Every new team starts on the free **Hobby** plan, no card required. See [Teams](/platform/teams).

2. **Give `ever-one` its address and key**

   Create an API key under **Account → API keys**, then:

   ```bash
   export ONE_URL=https://one-api.ever.co   # your installation's API address
   export ONE_API_KEY=one_…                 # the key you created
   ```

   Skip this step if you use the dashboard.

3. **Create a Project**

   A **Project** is the unit you deploy and manage. It tracks one data repo and has many environments (preview + production). Choose **New project → Ever Zero site** in the dashboard, or:

   ```bash
   ever-one call projects.import '{"repo_url":"https://github.com/acme/my-site"}'   # a data repo you already have
   ever-one call projects.create '{"name":"my-site"}'                               # or a new data repo
   ```

   The repo is a normal Git repo of **facts, not code**. See [Projects](/platform/projects).

4. **Set any secrets (optional)**

   Hosted rendering with a live model needs a model key, `AI_GATEWAY_API_KEY`. Set it under **Project → Secrets**; the repo references it **by name**, and the value is never committed. With no model key, the deterministic offline provider still renders a valid site. See [Environments](/platform/environments).

5. **Deploy**

   ```bash
   ever-one deploy --project my-site --env preview --wait   # an immutable PREVIEW deployment
   ever-one deploy --project my-site --wait                 # PRODUCTION, the default environment
   ```

   Or deploy and promote from the dashboard. Deployments are immutable, so [rollback](/platform/deployments#rollback) is instant.

6. **Verify it**

   ```bash
   ever-one deployments list --project my-site   # the project's deployments, newest first
   ever-one deployments logs dpl_…               # one deployment's steps, notes and message
   ```

## From your data repo, with the `0` CLI

`0` is the [Ever Zero](https://zero.ever.co) framework's command line, a different program from `ever-one` ([which is which](/#two-command-lines)). It works inside a data repo, and it can deploy that repo's site to Ever One. In PowerShell type `zero …` or `ever 0 …`, because a bare `0` is a number there.

Once its packages are released, this is the same path from the repo's side:

```bash
npm i -g ever-zero-cli                 # installs `0`, `zero` and `ever-zero`
npx create-ever-zero@latest my-site    # a new data repo
cd my-site
0 fact "Acme Robotics ships autonomous mobile robots to 200+ warehouses."

0 login                                # opens a browser to authenticate against one-app.ever.co
0 link --project <id>                  # binds this repo to an existing Ever One project
0 env add AI_GATEWAY_API_KEY prod-gateway-key --env production   # optional: a secret, by name

0 deploy                               # an immutable PREVIEW deployment, returns a URL
0 deploy --prod                        # production

0 inspect <deployment>                 # tier mix, route table, resolved providers
0 logs                                 # render logs
0 why <url>                            # which facts + skills produced a given page
```

Every teaching command (`0 fact`, `0 correct`, `0 always`) lands as a reviewable commit. See [Deploying an Ever Zero site with the `0` CLI](/platform/deployments#deploying-an-ever-zero-site-with-the-0-cli).

## What you get

After a production deploy your site serves from the managed runtime at the cheapest [render tier](https://zero-docs.ever.co/concepts/render-tiers) that can answer — most traffic with **no inference at all** — and you're metered only on what actually runs.

- **[Add a custom domain](/platform/deployments#custom-domains)** — Point your own domain at the production deployment.
- **[Invite your team](/platform/teams#members--roles)** — Add members and assign roles.
- **[Understand billing](/billing)** — Plans and time-only metering.
- **[Keep teaching](https://zero-docs.ever.co/cli)** — every change is a commit.
