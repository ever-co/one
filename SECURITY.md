# Security Policy

Thank you for helping keep Ever® One™ and its users safe. This page explains
how to report a security vulnerability and what happens after you do.

## Supported versions

Security fixes are made on the `develop` branch and reach production through
the `develop` → `stage` → `main` branches. We support:

| Version              | Supported                         |
| -------------------- | --------------------------------- |
| The `main` branch    | Yes                               |
| The `develop` branch | Yes                               |
| Older commits        | No: please update to the latest   |

This covers everything in this repository: the `ever-one` server and worker,
the web app, the plugins, the agents (`ever-node`, the runner and instance
agents), the documentation site and the container images built from it.

## Reporting a vulnerability

**Please do not report security vulnerabilities in public GitHub issues,
discussions or pull requests.**

Report them privately, in one of these two ways:

1. **GitHub private vulnerability reporting (preferred):** open
   <https://github.com/ever-co/one/security/advisories/new>. Only you
   and the maintainers can see the report, and we can discuss it, prepare the
   fix in a private fork and publish the advisory from the same place.
2. **Email:** <mailto:security@ever.co>.

Please include as much of the following as you can:

- the affected component (API endpoint, web page, plugin, agent, container
  image) and the commit;
- the type of issue (for example authentication bypass, missing authorization
  or workspace isolation, injection, XSS, SSRF, secret exposure, a node or
  agent escaping its sandbox);
- step-by-step instructions to reproduce it, with a proof of concept if you
  have one;
- the impact: what an attacker can do, and what access they need first;
- any configuration the issue depends on (plugins enabled, environment
  variables, reverse proxy, secret backend, how nodes connect).

Please test only against your own installation (for example a local
`docker compose --profile app up` stack). Do not test against
<https://one.ever.co> or other people's data, and do not run denial-of-service
or spam tests against our services.

## What happens next

- We aim to acknowledge your report promptly, and we keep you updated while we
  investigate and fix it.
- We fix confirmed issues on `develop`, ship the fix, and publish a GitHub
  Security Advisory (with a CVE when one applies) once the fix is available.
- We credit reporters in the advisory, unless you ask us not to.
- Please keep the details private until the advisory is published.

## Security notes for self-hosting

- Run with `ONE_DEV=0` and set `ONE_PUBLIC_URL` to the address people use.
- Set your own `ONE_SEAL_KEYS` (generate them with `ever-one keygen`) and keep
  them secret: they encrypt the secrets One stores. The keys in this
  repository's `justfile` and test code are public and only for a local
  machine.
- Behind a reverse proxy, set `ONE_TRUSTED_PROXIES` to the proxy's addresses
  and `ONE_CLIENT_IP_HEADER` to the header it writes (or
  `ONE_TRUSTED_PROXIES=none` with nothing in front), so rate limits and audit
  entries see the real client address.
- Serve the API, the web app and its live updates over HTTPS only, and keep
  PostgreSQL off the public network.
- The sign-in providers and their secrets are described in
  [Self-hosting](docs/self-hosting.md).
