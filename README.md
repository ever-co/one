# Ever One Platform

[uri_one]: https://one.ever.co
[uri_docs]: https://one-docs.ever.co
[uri_license]: https://www.apache.org/licenses/LICENSE-2.0
[uri_license_image]: https://img.shields.io/badge/License-Apache%202.0-blue.svg

![visitors](https://visitor-badge.laobi.icu/badge?page_id=ever-co.one-platform)
[![License: Apache 2.0][uri_license_image]][uri_license]
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/ever-co/one)

## 🌟 What is it

[Ever® One™][uri_one] - **The all-in-one Platform as a Service (PaaS)** - an open-source platform that gives your projects a team, deployments, environments, servers, domains, observability and billing, from a Git repository to production.

Ever One is one Rust binary over PostgreSQL, with a SolidJS web app, where every capability is a plugin. It runs on your machine, your servers or your Kubernetes cluster, and it is the managed home for sites & apps built with [Ever® Zero™](https://zero.ever.co) and other frameworks.

Ever® One™ is a part of [Ever® Platform™](https://ever.co) - The everything platform for businesses™.

## ✨ Features

Main capabilities:

- **Teams and roles** — organizations, members, invitations, role-based access, single sign-on with a team's own OpenID Connect provider, and an audit log
- **Projects and deploy from Git** — connect a Git host, detect how a repository builds, build it and deploy it in one flow
- **Deployments** — immutable preview and production deployments, promote and roll back, preview environments per pull request or branch
- **Environments and resources** — what each environment of a project runs, with its variables and secrets
- **Compute** — your own servers through the node agent, Kubernetes clusters, and machines at cloud providers through connected accounts
- **Builds and registry** — builds on runners, a cache, the workspace's registries and the built-in registry
- **Domains and networking** — custom domains verified over DNS, certificates, and a per-node edge proxy
- **Secrets** — workspace, project, environment and resource secrets, with pluggable secret backends
- **Jobs and operations** — one-off runs, scheduled jobs, durable programs with a live timeline, and operations workflows
- **Discovery and adoption** — see what already runs on a server and adopt it in place
- **Observability** — request, build and runtime logs, and live tails
- **Notifications and webhooks** — a team's notices to email, chat and other channels, and signed outgoing webhooks
- **Assistant, CLI and MCP** — an assistant panel, a command line, and a Model Context Protocol server for AI agents and IDEs
- **Billing** — time-only billing through Stripe: machine time by the minute, a spend cap, no seat fees
- **Plugin architecture** — every capability is a plugin with its own migrations and schema: a Rust crate on the server and, where it has pages, a SolidJS package in the web app

Read more in the [official documentation][uri_docs].

## 🔗 Links

- **<https://one.ever.co>** — Ever One SaaS (Important: it's currently in pre-release/testing mode, please use it cautiously).
- **<https://one-docs.ever.co>** — Platform Documentation.
- **<https://zero.ever.co>** — Ever Zero, the framework Ever One hosts.
- **<https://ever.co>** — get more information about our company products.

## 💻 Demo, Testing and Production

### Demo

Run the whole platform on your own machine with Docker Compose: see [Quick Start](#-quick-start).

### Production (SaaS)

Ever® One™ Platform SaaS is available at <https://one.ever.co>.

Note: it's currently in pre-release/testing mode, please use it cautiously!

### Staging

- Staging builds (using CI/CD, from the `stage` branch) are used to test releases before they are deployed to production.

## 🧱 Technology Stack and Requirements

- [Rust](https://www.rust-lang.org) (the toolchain pinned in `rust-toolchain.toml`) / [Tokio](https://tokio.rs) / [axum](https://github.com/tokio-rs/axum) — the API, the worker and the agents
- [PostgreSQL](https://www.postgresql.org) — the only required service: data, per-plugin migrations, the job queue
- [TypeScript](https://www.typescriptlang.org) / [SolidJS](https://www.solidjs.com) / [Vite](https://vite.dev) / [Tailwind CSS](https://tailwindcss.com) — the web app
- [Node.js](https://nodejs.org) (>= 24) / [pnpm](https://pnpm.io) workspaces / [Turborepo](https://turbo.build/repo) — the frontend monorepo
- [Docusaurus](https://docusaurus.io) — documentation site
- [just](https://github.com/casey/just) — the common development tasks

For Production, we recommend:

- [PostgreSQL](https://www.postgresql.org)
- [Kubernetes](https://kubernetes.io), [Docker](https://www.docker.com)

## 🧰 Apps & Packages

Ever One is a Cargo workspace plus a [pnpm](https://pnpm.io) / [Turborepo](https://turbo.build/repo) monorepo.

**Rust crates** (`crates/*`):

- `server` — the `ever-one` binary: serve, worker, migrate, openapi, plugins
- `core`, `plugin-api`, `plugin-host` — the core types and the plugin contract, registry and lifecycle
- `db` — the PostgreSQL pool, per-plugin migrations, the outbox and the job queue
- `plugins/*` — the server half of every capability
- `contracts/*` — the contracts between One, its agents and its plugins
- `node`, `runner-agent`, `instance-agent` — the agents that run on servers, runners and agent machines
- `k8s-render`, `edge-caddy` and the other crates — Kubernetes objects, the edge proxy and shared building blocks

**Apps** (`apps/*`):

- `app` — the SolidJS web app
- `docs` — the documentation site (renders `docs/`)

**Packages** (`packages/*`):

- `kit/*` — the design system: tokens, theme and UI components
- `runtime/*` — the API client, session, real-time and plugin host of the web app
- `shell/*` — the app shell
- `sdk/*` — the SDK frontend plugins import
- `plugins/*` — the web half of every capability

Other folders: `deploy/` (container images and examples), `docs/` (documentation content), `specs/` (the specifications each capability is built from), `examples/`.

## 📄 Documentation

Please refer to our official [Platform Documentation][uri_docs].

## 🚀 Quick Start

[Create a static App or install a signed GitHub release](docs/app-releases.md) with the Ever One CLI.

### With Docker Compose

- Clone the repo.
- Make sure you have a recent [Docker Compose installed locally](https://docs.docker.com/compose/install).
- Run `docker compose --profile app up`: it builds the `ever-one` image from source (the first build takes a while) and runs it with PostgreSQL.
- Open <http://localhost:8080> in your browser.
- Enjoy!

Notes:

- This is a local trial: development behaviour on a localhost address, published on this machine only.
- To serve other people, set `ONE_PUBLIC_URL` to their address, `ONE_SEAL_KEYS` (from `ever-one keygen`), `ONE_TRUSTED_PROXIES` (the proxy's addresses, or `none` with nothing in front) with `ONE_CLIENT_IP_HEADER`, and `ONE_DEV=0` (see `docker-compose.yml`).
- Sign-in providers and other self-hosting settings: see [Self-hosting](docs/self-hosting.md).

### Manually

#### Required

- Install [Rust](https://www.rust-lang.org/tools/install) (`rustup` picks the pinned toolchain).
- Install [Node.js](https://nodejs.org/en/download) (>= 24) and [pnpm](https://pnpm.io/installation).
- Install [Docker](https://docs.docker.com/get-docker) (for the local PostgreSQL) and [just](https://github.com/casey/just).
- Install dependencies with `pnpm install`.
- Run the platform:
    - `just db` — PostgreSQL on port `55441`
    - `just stack` — build the web app and run `ever-one serve --with-worker` on port `8970`
- Open <http://localhost:8970> in your browser.
- Enjoy!

Notes:

- For frontend work, run `just api` (API and worker on port `8970`) beside `just web` (the Vite dev server on port `5173`).
- `just verify` runs everything CI runs: lint, the Rust tests against PostgreSQL, the TypeScript typecheck and tests, and the web build.
- `just` with no argument lists every task.

### Production

- The platform image (`deploy/docker/one/Dockerfile`) holds the `ever-one` binary and the built web app; it needs only PostgreSQL. We recommend running it on Kubernetes for production workloads.

## 💌 Contact Us

- [Ever.co Website Contact Us page](https://ever.co/contacts)
- [Discord Chat](https://discord.gg/X2gUeNrrWH)
- For business inquiries: <mailto:ever@ever.co>
- Please report security vulnerabilities to <mailto:security@ever.co>

## 🔐 Security

Ever® One™ follows good security practices, but 100% security cannot be guaranteed in any software!
Ever® One™ is provided AS IS without any warranty. Use at your own risk!
See more details in the [LICENSE](LICENSE).

In a production setup, all client-side to server-side (backend, APIs) communications should be encrypted using HTTPS/WSS/SSL.

If you discover any issue regarding security, please disclose the information responsibly by following our [Security Policy](SECURITY.md) and not by creating a GitHub issue.

## 🛡️ License

We support the open-source community. If you're building awesome non-profit/open-source projects, we're happy to help — feel free to contact us at <mailto:ever@ever.co> to make a request.

This software is available under the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0) (Apache-2.0).

#### Please see [LICENSE](LICENSE) and [NOTICE](NOTICE) for more information on licenses

## ™️ Trademarks

**Ever**® is a registered trademark of [Ever Co. LTD](https://ever.co).
**Ever® Demand™**, **Ever® Gauzy™**, **Ever® Teams™**, **Ever® Rec™**, **Ever® Recu™**, **Ever® Works™**, **Ever® OpenSaaS™**, **Ever® One™** and **Ever® Zero™** are all trademarks of [Ever Co. LTD](https://ever.co).

The trademarks may only be used with the written permission of Ever Co. LTD. and may not be used to promote or otherwise market competitive products or services.

All other brand and product names are trademarks, registered trademarks, or service marks of their respective holders.

## 🍺 Contribute

- Please give us a :star: on Github, it **helps**!
- You are more than welcome to submit feature requests in the [issues](https://github.com/ever-co/one/issues).
- Pull requests are always welcome! Please base pull requests against the _develop_ branch and follow the [contributing guide](CONTRIBUTING.md).

## 💪 Thanks to our Contributors

Thank you to everyone who has built, tested and documented Ever One, including the team behind its earliest versions.

You can view a full list of our [contributors tracked by GitHub](https://github.com/ever-co/one/graphs/contributors).

<img src="https://contributors-img.web.app/image?repo=ever-co/one" />

## ⭐ Star History

[![Star History Chart](https://stats-github.ever.co/svg?repos=ever-co/one&type=Date)](https://stats-github.ever.co/#ever-co/one&Date)

## ©️ Copyright

#### Copyright © 2026-present, Ever Co. LTD. All rights reserved

## 🔥 P.S

- If you are interested in an Open Business Management Platform (ERP/CRM/HRM), check out our open-source [Ever Gauzy](https://github.com/ever-co/gauzy) platform.
- Explore the rest of the [Ever Platform](https://ever.co) family of products.
- [We are Hiring: remote developers](https://github.com/ever-co/jobs#available-positions)!
