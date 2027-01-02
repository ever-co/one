---
title: "Self-hosting vs. Hosted"
description: "Ever Zero and Ever One are open source — when to self-host and when to let Ever One run it."
sidebar_position: 3
---

**Ever Zero and Ever One™ are both open source, Apache-2.0.** You can run all of it yourself, forever, free. The hosted service at [one-app.ever.co](https://one-app.ever.co) is the optional managed home that removes the ops work, and you pay for exactly one thing there: **machine time**. This page explains the choice.

## The two halves

| | **Ever Zero** (framework) | **Ever One** (platform) |
|--|--|--|
| Repo | [`ever-co/zero`](https://github.com/ever-co/zero) | [`ever-co/one`](https://github.com/ever-co/one) |
| License | **Apache-2.0** (incl. `@ever-zero/plugin-ui`) | **Apache-2.0** |
| What it is | the framework that renders your site | teams, deployments, managed runtime |
| Where it runs | your machine / your infra | our machines, yours, or both |
| Cost | free | free to self-host; hosted is billed per minute of machine time |
| Docs | [zero-docs.ever.co](https://zero-docs.ever.co) | these docs |

Ever Zero is the framework; Ever One is the optional managed home; **both are Apache-2.0**. We sell the hosting, never the lock-in, and we bill it **per time**.

## Self-host the framework

Everything renders and deploys without Ever One. `0` is the Ever Zero framework's own CLI ([not Ever One's](/#two-command-lines)):

```bash
0 build                                   # produce a portable Nitro server bundle (ever.output/)
node ever.output/server/index.mjs         # run it anywhere Node runs
```

From there it deploys like any container image — to a VM, a PaaS, or your own Kubernetes cluster behind your own ingress. The `@ever-zero/plugin-ui` dashboard is Apache-2.0 and runs locally with `0 ui`. See the framework's [Deploying guide](https://zero-docs.ever.co/guides/deploying).

You self-host when you want full control of infrastructure, data residency, or cost — and you're happy to run the ops.

## Use Ever One

Ever One adds what a single self-hosted repo doesn't have:

- **[Teams & roles](/platform/teams)** — multi-tenant organizations, RBAC, SSO (Enterprise).
- **[Managed execution](/platform/environments)** — hosted rendering + the AI Agent, metered, no infra.
- **[Deployments](/platform/deployments)** — immutable preview/production, instant rollback, custom domains.
- **[Billing](/billing)** — usage-based plans via Stripe.

You use the hosted service when you'd rather ship than operate.

## You can switch

Because your site is a **data repo of facts** — not code coupled to a host — moving between self-hosted and hosted only changes where it is deployed: to an Ever One [project](/platform/projects), or with `0 build` and your own pipeline. The repo, content, and teaching are identical either way. Nothing locks you in.

## Sign-in providers (self-hosted Ever One)

Everyone can sign in with an email link. A sign-in provider adds a button once its `login-*` plugin has credentials; without them it stays dormant (no button), so one image serves every environment.

| Provider (id) | Variables | Callback URL to register |
|---|---|---|
| Ever ID (`ever-id`) | `ONE_LOGIN_EVER_ID_CLIENT_ID`, `ONE_LOGIN_EVER_ID_CLIENT_SECRET`, `ONE_LOGIN_EVER_ID_ISSUER` (default `https://auth.ever.co`) | `<ONE_PUBLIC_URL>/v1/auth/oauth/ever-id/callback` |
| Rauthy (`rauthy`) | `ONE_LOGIN_RAUTHY_CLIENT_ID`, `ONE_LOGIN_RAUTHY_CLIENT_SECRET`, `ONE_LOGIN_RAUTHY_ISSUER` (default `https://auth.ever.co`) | `<ONE_PUBLIC_URL>/v1/auth/oauth/rauthy/callback` |
| GitHub, Google, LinkedIn, Facebook (`github`, `google`, `linkedin`, `facebook`) | `ONE_LOGIN_<ID>_CLIENT_ID`, `ONE_LOGIN_<ID>_CLIENT_SECRET` | `<ONE_PUBLIC_URL>/v1/auth/oauth/<id>/callback` |

The client secret is a secret; the other variables are not. Credentials can also go in `ONE_PLUGIN_CONFIG` under the plugin's id, for example `{"login-ever-id": {"client_id": "…", "client_secret": "…"}}`. Ever ID and Rauthy are OpenID Connect: register a confidential web client with the authorization code flow, PKCE and the scopes `openid email profile`.

`ONE_LOGIN_PROVIDERS` chooses which configured providers to offer, in button order:

| `ONE_LOGIN_PROVIDERS` | Offered |
|---|---|
| unset or empty | every configured provider (Ever ID first when both it and Rauthy are configured) |
| `ever-id,rauthy` | Ever ID, then Rauthy |
| `ever-id` | Ever ID only |
| `rauthy` | Rauthy only |

A configured provider the list leaves out shows no button and signs no one in; the server logs one line about it at start-up. A listed id that has no credentials (or a misspelt one) logs a warning and shows no button. People keep their other ways in: an email link, or any offered provider whose verified email matches their account.

## Your Terms and Privacy Policy (self-hosted Ever One)

The people who use your server agree to your terms, so the sign-in pages link to the two pages you name:

| Variable | What it is |
|---|---|
| `ONE_TERMS_URL` | the address of your Terms, for example `https://example.com/terms` |
| `ONE_PRIVACY_URL` | the address of your Privacy Policy |

With both set, the sign-in page, the single sign-on page and the page an email link opens say "By continuing you agree to the Terms and acknowledge the Privacy Policy.", with a link to each. With one set, they name only that one. With neither, they say nothing about terms. An address that does not start with `http://` or `https://` is left out, and the server logs a warning at start-up. Both can also go in `ONE_PLUGIN_CONFIG`: `{"auth": {"terms_url": "…", "privacy_url": "…"}}`.

## Plan limits (self-hosted Ever One)

An installation without a payment provider has no plan limits: every team has every feature, including its own servers, clouds, Kubernetes and single sign-on, and nothing pauses, however much time is used. Usage is still measured and shown in **Team → Billing**.

The limits of the [plans](/billing#plans) apply once the installation has a payment provider. In `ONE_PLUGIN_CONFIG`, these settings under `"billing"` turn them on as well:

| Setting | What it does |
|---|---|
| `provider` | Names the payment provider, for example `"stripe"`. The limits then hold even while the provider's key is missing, so set it on every installation that sells. |
| `plans` | Your own plans, in place of the default ones. One must have the key `hobby`: every team starts on it. |
| `rates`, `control_plane` | Your own prices for time past what a plan includes. |

For example, without a payment provider, this gives every team ten hours of runner time a month and its own servers:

```json
{"billing": {"plans": [{"key": "hobby", "name": "Team", "price_minor": 0, "included": {"runner_seconds": 36000}, "features": ["byo_servers"]}]}}
```

The features are `byo_servers`, `byo_clouds`, `byo_kubernetes` and `sso`. The server logs at start-up when it has no plan limits, and warns when the provider you named is not configured.
