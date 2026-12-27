# Ever One™ documentation site

The [Docusaurus 3](https://docusaurus.io/) site served at **https://one-docs.ever.co** — the docs and
product information for **Ever One™**, the open-source (Apache-2.0) all-in-one platform for Ever apps.
It is the workspace package `ever-one-docs` in the `ever-co/one` repo.

The platform itself — the dashboard users sign in to — stays at **https://one-app.ever.co**; this site
only documents it. The product page is **https://labs.ever.co/one**.

## Layout

- **App (this folder)** — `apps/docs/`
    - `docusaurus.config.ts` — site config (local search, optional Algolia/Sentry, Mermaid, redirects
      from earlier slugs)
    - `sidebars.ts` — sidebar configuration
    - `src/` — theme overrides (navbar: the Ever wordmark links to https://ever.co, the `/ one`
      crumb to this site's root; footer, search) and CSS
    - `static/` — logo SVGs and the favicon
- **Docs content** — the repo-root `docs/` folder. Docusaurus reads it through `docs.path: '../../docs/'`.

## Local development

From the repo root:

```bash
pnpm install
pnpm dev:docs        # dev server on http://localhost:3000
pnpm build:docs      # production build into apps/docs/build
pnpm --filter ever-one-docs serve
```

The build fails on a broken internal link (`onBrokenLinks: 'throw'`).

## Deployment

`.github/workflows/k8s-build-docs.yml` builds `.deploy/docker/docs/Dockerfile` and pushes `ghcr.io/ever-co/ever-one-docs:{dev,stage,prod}` + `:sha-<sha>`.
The `:prod` image is the one served at one-docs.ever.co.
