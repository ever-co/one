---
title: "Running Ever One Locally"
sidebar_label: "Contributing"
description: "Run the Ever One platform from its repository for local development."
sidebar_position: 10
---

Ever One™ is developed in [`ever-co/one`](https://github.com/ever-co/one): a Rust backend
(tokio/axum) and a TypeScript/SolidJS frontend. This page is for contributors running the platform itself —
if you just want to ship a site, start with the [Quickstart](/quickstart), not this.

## Prerequisites

- **Rust** (the toolchain pinned in `rust-toolchain.toml`)
- **Node 24+** and **pnpm**
- **Docker** (for the local PostgreSQL)
- [`just`](https://github.com/casey/just) for the common tasks

## Run the platform

```bash
pnpm install
just db       # PostgreSQL on :55441
just stack    # build the web app and run `ever-one serve --with-worker` on :8970
```

For frontend work, run the API and the Vite dev server side by side:

```bash
just api      # API + worker on :8970
just web      # Vite dev server on :5173 (proxies /v1 and /rt to :8970)
```

`docker compose --profile app up` runs the whole platform (one binary + PostgreSQL) on :8080.

## Check your change

```bash
just verify   # everything CI runs: lint, Rust tests against PostgreSQL, TypeScript typecheck and tests, the web build
```

## Preview the docs

These docs are the Markdown in the repo-root `docs/` folder, rendered by the Docusaurus 3 app in `apps/docs`:

```bash
pnpm dev:docs           # dev server on http://localhost:3000
pnpm build:docs         # production build (fails on a broken internal link)
```
