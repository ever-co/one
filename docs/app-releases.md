---
title: "Install and publish an App"
description: "Create a static App or install a signed public GitHub release with Ever One."
---

A public repository can distribute an App directly to users. No catalog registration, account or AI job is needed for a local static app. This preview requires a build of `ever-one` that lists `app` and `install` in its help. Use `ever one` with the Ever router, or run `ever-one` directly.

## Install from a GitHub URL

For a publisher you already trust on this computer, run one command.

```sh
ever one install https://github.com/ever-co/one-app-example
```

Open the printed address in a browser on the same machine. The [example App](https://github.com/ever-co/one-app-example) includes a health check. Keep the terminal open while using the app and press Ctrl+C to stop it. The address is private to this run. Treat it as sensitive.

### First use

Obtain the publisher's P-256 public key in PEM format. Check its fingerprint through an independent trusted channel. For the [v1.0.0 example key](https://github.com/ever-co/one-app-example/blob/v1.0.0/publisher.pem), the SHA-256 fingerprint of the DER-encoded public key is `361043043e1dc834192949c2151d35fba68c982c7670fa8eda163de73a571454`. You can calculate it with `openssl pkey -pubin -in publisher.pem -outform DER | openssl dgst -sha256`.

```sh
ever one install https://github.com/ever-co/one-app-example \
  --publisher-key publisher.pem --dry-run --json

ever one install https://github.com/ever-co/one-app-example \
  --publisher-key publisher.pem --remember-publisher
```

Omit `--remember-publisher` to trust the supplied key for this invocation only. The flag records the key only for this repository after checking the release. A different key cannot overwrite an existing one. For automation, an absolute `ONE_APP_PUBLISHER_KEY` path supplies a fallback for repositories with no saved key. One never searches the current checkout for verification keys. Exit 6 means an independent publisher decision is needed. A signature identifies the publisher and authenticates the package. Review what the app does before running it.

### Versions and offline use

- A repository URL selects the latest public release. A URL ending in `/releases/tag/v1.0.0` selects that tag. Use `--digest sha256:…` with the package digest from the dry run for an exact content pin. The attachment's file hash is a different value.
- One uses [GitHub's public download links](https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases) by default. To additionally require an API-reported asset digest and exact byte count, use `--require-asset-digest`. This option uses anonymous REST request quota. Neither path forwards One credentials.
- `--dry-run` verifies a local plan without saving or starting an app. The running installer reports `releaseFile` under the user's `.ever/apps` directory. Pass that path with `--release-file` and the same repository URL to restart offline. The installer checks the signature, identity and contents again.
- The local host binds IPv4 loopback on a random port and serves the signed static assets at a fresh `.localhost` origin. It checks the Host header and limits scripts and requests to the same origin. Use a modern browser that resolves `.localhost`. No source code is checked out. Services, identity rules and unsupported forms are refused before launch.

## Create and publish

```sh
ever one app new paper
cd paper
ever one app check
ever one app keygen --out ../paper-publisher.der
```

Edit `public/index.html`, check the health file and commit your changes. To adopt a project with an existing `public/` folder, run `ever one app init --name paper` at its root instead of creating a starter. The shared document is `.works/works.yml`. Review the output folder before signing. Keep the private key outside the repository. Distribute only the public PEM.

```sh
ever one app pack --repository https://github.com/OWNER/REPOSITORY \
  --tag v1.0.0 --commit "$(git rev-parse HEAD)" --key ../paper-publisher.der
```

Create a GitHub release on that commit with the same tag. Attach the generated `ever-app-release.json`. The file contains a signed package and prebuilt outputs. The publisher supplies the commit. Signing does not prove that the build came from that commit. The installer accepts up to 64 MiB decoded and 96 MiB of attachment bytes. This version packages one runtime form at a time. Worker packaging expects prebuilt modules in a dedicated folder. Container packaging needs `--image registry.example.com/owner/name@sha256:…`.

## Deploy separately

Use `ever one deploy https://github.com/OWNER/REPOSITORY --plan` to review a trusted **source build**. A missing published attachment never triggers a build.

For a signed, digest-pinned container with explicit public access and no extra service requirements, configure the usual One connection (`ONE_URL` and `ONE_API_KEY`) and run `ever one install URL --publisher-key publisher.pem --target tgt_ID --dry-run`. This checks the signed package and asks One for a deployment plan. Review the plan before running without `--dry-run`. One retains its normal confirmation and target policy checks. A plan alone proves no deployment. Private gateway routing, managed services and worker deployment require separate runtime support.

## Verify the CLI

From the repository root, run `python3 scripts/test-app-install.py /path/to/ever-one --router /path/to/ever`. The test uses an isolated home, a disposable publisher, a loopback browser endpoint and a local deployment API fixture. It needs no cloud credentials.
