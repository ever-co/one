---
title: "Install and publish an App"
description: "Create a static App or install a signed public GitHub release with Ever One."
---

A public repository can distribute an App directly to users. No catalog registration, account or AI job is needed for a local static app. This preview requires a build of `ever-one` that lists `app` and `install` in its help. Use `ever one` with the Ever router, or run `ever-one` directly.

## Your first app

In a terminal, run `ever one app new` for a guided start. Enter a new folder name and choose a starter. The prompt suggests the web starter when it finds the worker runtime, otherwise a static site. Press Enter at the name prompt to cancel. A named command like `ever one app new notes` always starts with the static site unless you pass `--template`. In an empty directory, `ever one app new --here` uses the directory name.

Start in a directory you can write to. Use a new folder name. The following example skips Git setup so you can try it before configuring a Git identity.

```sh
ever one app new field-notes --template static --no-git
cd ./field-notes
ever one dev
```

Open the printed address. Edit the heading in `public/index.html`, save and refresh. Check `/health.json` at the same address. You should see a JSON response with status `ok`. Stop with Ctrl+C. From that folder run `ever one app check` and `ever one dev test`. Run `ever one dev` again to continue editing. If the name is taken, choose a fresh name instead of overwriting an existing folder.

In the One console, **Apps → New app → Starter template** prepares this command for your terminal. It works even with an empty catalogue. Turn off **Create a Git repository and first commit** to match the example. Leaving it on requires Git with a configured name and email. Public access is optional for static sites and takes effect only on deployment.

| Starter | First thing to try | Health path |
| --- | --- | --- |
| Static website | Edit `public/index.html` | `/health.json` |
| JavaScript worker | Edit `dist/index.js` and refresh | `/health.json` |
| Web app with SQLite | Choose Ana from the test people link and edit a note | `/health` |

Both worker starters need Linux x86-64 or WSL with the One worker runtime and Bubblewrap. Run the command in a shell that supports `&&`, such as Bash.

For help from a coding tool, select **My coding agent**, enter an optional short idea and review the prompt before copying it. The idea stays in the dialog. Only include information you want to share with the tool you paste it into. Closing the dialog or changing teams discards the draft. The prompt asks the agent to stop before requesting new permissions, signing or deploying. Review the agent's actions yourself.

## Pick a starter on one computer and open it on another

To make a folder immediately, use `ever one app new`. To save a private choice in your team first, use a One server built with `plugin-app-studio`. Configure `ONE_URL` and `ONE_API_KEY` for the same workspace on both computers. Use the 26-character workspace ID. Choose `static`, `worker` or `web`.

```sh
ever one app sessions start field-notes --template web --workspace "$WORKSPACE_ID"
ever one app sessions list
```

In **Apps → New app**, choose a private template and select **Save starter to workspace**. The button appears when the server offers Studio and your role permits it. The dialog shows the open command when the choice is saved. The folder name and starter are visible to workspace managers. The Git option only affects the local command.

On the other computer, use the session ID starting with `crs_` from the output. Run this in the parent folder where you want your new project.

```sh
ever one app sessions open "$SESSION_ID" --workspace "$WORKSPACE_ID"
cd ./field-notes
ever one dev
```

The CLI checks its own bundled starter against the saved digest before writing. If the versions differ, use a matching CLI or choose a new session. Open requires a new directory. Add `--no-git` to skip Git initialization and the first commit. A session remembers the original starter choice only. Share your subsequent edits through Git.

Use `--json` on start, list or cancel for automation. If a start loses its reply, retry the same selection with the same `--request-key` (a ULID). Scripts can supply the key on the first attempt. Sessions expire after 30 days. Close one sooner with `ever one app sessions cancel "$SESSION_ID" --workspace "$WORKSPACE_ID"`. Your local files remain in place. Saving a template starts no agent, creates no hosting resources and carries no charge.

## Install from a GitHub URL

Run one command. On first use One asks for the publisher's full public key fingerprint. Get it independently from someone you trust.

```sh
ever one install https://github.com/ever-co/one-app-example
```

Open the printed address in a browser on the same machine. The [example App](https://github.com/ever-co/one-app-example) includes a health check. Keep the terminal open while using the app and press Ctrl+C to stop it. The address is private to this run. Treat it as sensitive.

To prepare this command in the One console, open **Apps**, choose **Install from GitHub**, and paste the public repository URL or a `/releases/tag/VERSION` link. Copy the command and run it in your terminal. The dialog works with an empty catalogue. Pasting a link does not contact GitHub, register the repository or start an install.

If your team uses [publisher approval](#use-a-team-approved-publisher-for-one-local-launch), you can turn on **Use workspace approval for this install**. The command includes the current workspace ID. Check that the CLI is connected to that One server. You can also copy the workspace ID under **App publishers**.

### First use

If the publisher committed `publisher.pem` at the release tag, paste the independently obtained fingerprint when prompted. One fetches the key from that exact tag, checks the fingerprint and verifies the signed content. It asks whether to remember the key for this repository. Leave the prompt blank to cancel. You can also supply the fingerprint with `--publisher-sha256` for automation.

Alternatively obtain the publisher's P-256 public key in PEM format. Check its fingerprint through an independent trusted channel. For the [v1.0.0 example key](https://github.com/ever-co/one-app-example/blob/v1.0.0/publisher.pem), the SHA-256 fingerprint of the DER-encoded public key is `361043043e1dc834192949c2151d35fba68c982c7670fa8eda163de73a571454`. You can calculate it with `openssl pkey -pubin -in publisher.pem -outform DER | openssl dgst -sha256`.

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

### Reopen an installed App

Choose to remember the publisher to make the installation available by name. Add `--no-run` when you want to install it now and open it later.

```sh
ever one install https://github.com/ever-co/one-app-example \
  --publisher-key publisher.pem --remember-publisher --no-run
ever one app list
ever one app run one-app-example
```

Listing and running work offline. One verifies the saved attachment again against its repository, publisher and package digest. When two repositories use the same name, give the full repository URL to `app run`. A tag or `--digest` can pin the installed version. Damaged entries are excluded from the list and reported with a nonzero exit code. With a one-time publisher key One saves the file for explicit verification but leaves the named installation unchanged.

```sh
ever one app check-update one-app-example
```

The check compares the current local package with the latest public release. It makes no changes. A different package might be newer or older. Review the printed tag and digest before running the suggested install command. One remembers the package digest at each installed tag. Both the update check and installation refuse a different package advertised at that tag. Earlier attachments remain on disk. A successful install with the remembered key selects the local version for the next run.

### Update a remembered App

The local `install --dry-run`, `app check-update` and `app update` commands compare the signed requests with those of the selected release for the same repository and publisher. A new installation uses the standard S1 defaults. Read the changes before deciding. For example, a switch from members to public access appears as a wider request. The comparison describes the document. Local serving stays on loopback.

Use `--json` to read `review.rights`, `review.expandedRights`, `review.roles`, `review.needs`, `review.tools` and `review.migrations`. Check the status separately. An authenticated release can return `refused` and exit 2 with a review when the local host cannot provide a requested service. A direct local install also gives this review on refusal, even without `--dry-run`. Read `requires` for the host features and `next` for guidance. A release with an unsupported service cannot save a new publisher key or start code. The current version stays selected. A failed signature, tag, digest or App name check returns no review. The review grants no access and never runs a migration.

Run `ever one app update one-app-example` to verify the latest release with your saved key. One displays the tag, version and package digest. Review these values. To change the local selection, repeat with `--tag TAG --digest sha256:…` using the exact values from the check. The tag and digest together protect against the latest release changing between commands. Use `--release-file PATH` on both calls to update from a signed attachment offline. The command refuses a changed app name or a publisher that differs from the saved one.

### Restore a local release

```sh
ever one app versions one-app-example
ever one app rollback one-app-example --tag v1.0.0 \
  --digest sha256:d27e82d8a6dc2fa06e46de109a163f8606c46f6dec1ff10dceff7b77aa200e8f --dry-run
```

The star marks the version selected for the next local run. Review the tag and package digest, then repeat without `--dry-run` to select it. Both commands work offline and recheck the signed attachment, publisher, repository, tag and package. A missing or damaged release cannot be selected. `app versions` reports a count of unverifiable receipts and exits with status 2 when it finds one. Only installs saved with a remembered publisher enter this history.

Rollback changes the next `ever one app run`. An already running gateway keeps serving its original copy until you stop it. Remote deployments and their data are unaffected.

### Export, archive and restore offline

```sh
ever one app export one-app-example --out backup.json
ever one app archive one-app-example
ever one app list --archived
ever one app restore one-app-example
```

Archive and restore show a proposed command on the first call. Check the repository and repeat that command with the printed `--digest sha256:…` to apply the change. An archive leaves the active list and cannot be launched, updated, reinstalled or rolled back until restored. The publisher, release files, tag pins and version history stay on this computer. Already running copies and remote apps stay up.

Export writes the original signed attachment to a new file. Use `--archived` to select an archived App or `--digest sha256:…` to require exact contents. On another computer supply the same repository URL, the exported file via `--release-file` and an independently trusted publisher key. The export contains no saved trust decision, running state or remote data.

## Develop without a cloud account

```sh
ever one app new paper
cd paper
ever one dev
```

Open the printed address. Edit `public/index.html` and refresh the browser. The preview checks the app document and output files again after edits. If validation fails or the app starts asking for a service or sign-in policy it cannot provide, the preview pauses until you fix it. Use `--port 8080` to choose a loopback port or `--json` for the readiness record. With `app new --no-git`, you can try this without Git or a configured commit identity.

While the preview is running, use a second terminal in the same folder on Unix or WSL.

```sh
ever one dev open
ever one dev open --json
```

The first command prints the verified address and asks the system browser to open it. On a headless machine without a launcher, open the printed address yourself. The JSON form returns the address without starting a browser. Both commands require a live preview and refuse a different folder, a stale record or a paused worker. For a worker, `ever one dev open --as Ana` switches to Ana and waits for confirmation before opening. Use `--as Visitor` to return to anonymous access.

Development and installed static files pass through the same local One gateway. Each run has an ephemeral store and signing keys. No separate app port, provider credentials or repository commands are needed. Keep `.ever/secrets.env` ignored and untracked. The default starter serves static files. It does not emulate remote databases, provider services or sign-in.

### Build a full example with SQLite and roles

Use the `web` template on Linux x86-64 or Ubuntu in WSL. The distributed worker runtime and Bubblewrap are required. No package download, account, model provider or agent is needed to start the prebuilt example.

```sh
ever one app new field-notes --template web
cd field-notes
ever one dev
```

Open the App address. The preview starts as Visitor, with no access to saved notes. Open the separate test people link and choose Ana. Refresh the App, then select **Add examples**. Edit a note and save it. Switch to Ben and refresh to see the same notes with read-only access. The worker verifies the SDK identity and checks the administrator role on every write. Use `--no-git` when you do not want a local repository. The web starter refuses `--public`.

The generated folder includes a Hono worker, Solid page, stylesheet, SQL migration, health check, read operation, lockfile, tests, guidance and the prebuilt JavaScript and assets. Change `src/worker.ts`, `src/page.tsx` or `src/ever-app.css` and rebuild. With the versions of Node and pnpm named in the project, run the following in the generated folder.

```sh
pnpm install --frozen-lockfile --ignore-scripts
pnpm check
pnpm test
pnpm build
ever one app check --local
ever one dev test --as Ana -- node tests/gateway.mjs Ana
ever one dev test --as Ben -- node tests/gateway.mjs Ben
ever one dev test --as Visitor -- node tests/gateway.mjs Visitor
```

The SDK and token packages are pinned preview archives in `vendor/`. Other build dependencies need a registry or populated cache. This is a local example. Signing and verifying its package does not approve data or agent access on a deployment target.

### Inspect an App repository

Use the install command above for a signed release. To inspect source before deploying, sign in to a One server with a Git host reader and run

```sh
ever one deploy https://github.com/ever-co/one-app-example --plan
```

For this private example the plan stops with exit code 1 and zero operations. One found an App document, so it leaves the Dockerfile and other build hints alone. The console output distinguishes declared facts, guesses and verified placements. An empty target list here means that no placement has been verified. A repository's default branch may differ from its latest signed release.

For an App you maintain, check out the source and run `ever one app check`. Use `ever one dev` for a supported local preview. The public static folder workflow below requires explicit public access. A builder override or `--yes` cannot publish an App by ignoring its document.

**Server configuration.** A server with the GitHub provider already configured can read public repositories. For anonymous inspection only, set `"vcs-github": {"public_read": true}` in the server's plugin configuration. This mode accepts only public github.com reads. It ignores connection environment settings and refuses a mix of connection fields and `public_read`. It cannot create a connection, publish a branch or start a checkout. If the public API is rate limited, wait for the reported interval. Direct signed installs do not need this provider.

### Adopt a project without running it

From a folder without an App document, ask One to inspect the project. This works offline. No script, build or agent runs. Nothing is written by the inspection.

```sh
ever one app draft --name notes
ever one app draft --name notes --json
```

Review the proposed document, detected framework, safe start suggestion, service hints and questions. The structured report distinguishes a field found at a file and line from a guess with a reason. It omits arbitrary commands, variable values and provider account settings. To accept, replace the example digest below with the one from that report.

```sh
ever one app init --name notes --from-draft sha256:REVIEWED_DIGEST
ever one app check
```

Use the same `--dir` and `--name` options on both calls. The digest covers the proposed settings and project location. It is separate from the signed release digest. A changed proposal, an existing document or a symlinked destination stops creation. The resulting `.works/works.yml` has private defaults. Review all services, permissions and external connections separately before publishing.

- For an existing static site, designate a folder such as `public/` or `dist/` containing the final files. A root HTML file is a hint to prepare a dedicated output folder. One never proposes packaging the entire source tree.
- For a Zero project using the core and HTML kit, render the reviewed site into a dedicated folder first. The static package includes the final files. Dynamic routes, model access and data services require their own configuration.
- For a worker, the detector can read a prebuilt JavaScript entry, fixed compatibility date and optional assets from `wrangler.toml`, `wrangler.json` or `wrangler.jsonc`. In JSONC you can keep line comments, block comments and a trailing comma after the last member or array element. JSON stays strict. Duplicate JSON keys, ambiguous configuration files and unfinished comments stop the draft. Provider resource identifiers and secrets stay out of the document. Check the reported binding categories before packaging.
- For a container, the proposal requires you to supply the separately built image by digest at packaging time. Run `ever one dev` only for supported local forms. For a stack or monorepo, choose one component directory with `--dir`.

### Review permissions before building

Run the following command in an App folder to see the access requested by `.works/works.yml` compared with the platform defaults.

```sh
ever one app check --rights
```

To compare an edit against a saved document for the same App, pass the earlier file. You can also select the kind of target and environment through a saved report.

```sh
ever one app check --rights --previous-document ../original.yml --json
ever one app check --rights --target-report ../node.json --environment staging
```

The first command reads only the two documents. The default comparison uses the local target and the development environment. The report includes the rights hash, each access change, roles, requested services and schedules. It omits setting values, free-form descriptions, source code and SQL. Use `--local` as well to check the actual preview files and required settings.

A document comparison records no approval. The previous request may differ from the rights someone actually granted. A signed installation plan also authenticates the publisher and release bytes and can describe individual tool and migration hashes. The rights hash alone does not identify a package.

### Check a target before deploying

Run these commands from the App folder. No project code runs and no target is contacted.

```sh
ever one app check
ever one app check --local --json
ever one app check --target-report edge.json --target-report node.json --environment staging --json
```

The first command validates the document. The second compares it with the local development profile and checks the prebuilt files for `.works/works.yml`. It includes a `localReport` object that you can save separately. The worker form needs a detected runtime. A successful check does not start the sandbox or grant any services.

With a configured One account, list your workspace targets and save the report of a healthy target. Use a new filename to keep earlier reports.

```sh
ever one app targets
ever one app targets --report tgt_ID > workspace.json
ever one app check --target-report workspace.json
```

Add `--server-group NAME` to check a node's current membership. The report uses the target's latest health observation. A flat GitOps target also requires a healthy Kubernetes observer in this workspace. The earlier of the two checks determines freshness. The report describes public development placement on supported container hosts, including static files built into an image. It assumes no managed data services or private network. You still need the build service, registry and appropriate access policy. A healthy observer does not prove that the GitOps controller has applied a release.

For a proposed deployment, use an [S1 capability report](../specs/089-app-document-release/contracts/S1-app-spec.md) for each target. Each JSON file must name a supported kind and include a `checkedAt` timestamp within the last 24 hours. Supply up to 16 reports. The first is primary unless you select `--local`. If it fails, `fits` lists the other matches by input position, such as `report-2`. A saved report compares declared capabilities only. The deploy command still has to verify the current target, permissions and package.

The result includes the form, how the target could provide each need and any chosen database engine. A failed comparison exits with status 1. An unreadable, malformed or stale report exits with status 2. Use `--environment` with saved reports to check an environment other than development.

### Return to a running preview

On Unix, run `ever one dev` again from the same folder. It prints the existing URL and exits. The original terminal continues to serve the App. Add `--json` to see `"reused": true`. A different explicit port, changed folder record or paused preview stops reuse. Ctrl+C in the original terminal ends the preview. The next start gets a fresh address and process key.

Keep `.ever/` ignored by Git. One needs user-only file permissions for `.ever/gateway.lock` and your profile records under `~/.ever/dev/gateways/`. In WSL, use the Linux filesystem if your mounted drive cannot enforce Unix file permissions. Each run checks the private profile, lock and a fresh response from the loopback process. The folder alone cannot supply an address. Never copy a lock into another checkout. The installed release and Windows-native static preview run independently.

### Develop and install a worker

On x86-64 Linux, including WSL, a One distribution with the verified [workerd](https://github.com/cloudflare/workerd) runtime runs workers immediately. This profile needs a glibc system with Bubblewrap at `/usr/bin/bwrap` and unprivileged user namespaces. It was tested on Ubuntu 24.04. It does not search the App folder or PATH, run a package manager or download code at launch.

```sh
ever one app new clock --template worker
cd clock
ever one dev
```

For a source build without a bundled runtime, set `ONE_APP_WORKERD` once to an absolute, independently trusted executable outside the App folder. An invalid override stops startup.

For an offline distribution with `bin/ever-one`, use `python3 scripts/stage-app-worker.py PREFIX /absolute/path/to/workerd`. Supply the executable from `@cloudflare/workerd-linux-64` version `1.20261227.1`. The packaging tool verifies the pinned SHA-256 before writing `libexec/ever-one/workerd` under that prefix. One rechecks the binary at startup and rejects replacements during reloads. Run `python3 scripts/test-app-worker.py PREFIX/bin/ever-one --router PREFIX/bin/ever` to exercise this distribution.

One supplies a different internal key each time the worker preview or installed App starts. Before accepting a worker, the CLI checks that a request sent directly to the new socket without the key receives HTTP 403. The worker's trusted entry module removes the key and forwarding headers before invoking App code or returning assets.

Open the printed URL for a JSON response and try `/health.json`. Edit `dist/index.js` and refresh. Invalid code pauses the preview until a valid edit is saved. The starter needs no package install or build step. For a framework project, run its trusted build separately and put the prebuilt ES modules in the output directory named by the entry path.

To change the test person, keep `ever one dev` running and open the **peopleUrl** link it prints for a local worker. Choose a name and refresh your App tab. The switcher runs at `apps.localhost` on the same port, separate from the App's origin. The choice also applies to other local previews of this folder using the same profile and roles.

Keep the full link private, including in JSON logs. Its fragment lets the holder read and change the test selection for this run. The page clears the fragment from the address bar. Reopen the link printed by the current command after closing or reloading that page. Changes to people or roles require a restart. Static previews and installed releases have no switcher.

Alternatively, open another terminal in the same folder and run one of these commands. Refresh the page when the command returns. A running gateway confirms that it applied the change. Before startup, the command saves your choice for the next preview. Use `--json` to distinguish a live change (`live: true`) from a saved one. A paused or unverified gateway cannot acknowledge a change.

```sh
ever one dev people
ever one dev as Ana
ever one dev as Ben
ever one dev as Visitor
```

Ana has the sample administrator role. Ben is a user. Visitor is anonymous and is the initial setting. One remembers the choice per folder under your home directory. Add `--dir PATH` to select the project from elsewhere. Start without deployment credentials, a remote environment or a services URL. The worker gateway keeps the folder's encrypted signing keys in your private profile. Each run gets a new signed local policy, switch link and session store. Another checkout or an installed release has separate keys. The gateway signs a short-lived identity for each test person in environment `local`. No browser session, workspace membership or account is created. Static files and installed releases never receive a test person. Live service grants are outside this preview.

For a custom role, add a definition under `spec.access` in `.works/works.yml`. The app needs to check the verified roles when handling a protected request.

```yaml
access:
  roles:
    - name: editor
      description: Edit a document
```

This adds the test person `role-editor`. To test a group, create `.ever/dev.yml` at the project root.

```yaml
groups:
  - name: writers
    roles: [editor]
people:
  - name: Jo
    groups: [writers]
  - name: Kim
    roles: [user]
```

Restart `ever one dev`. Run `ever one dev as Jo` to test the editor grant and `ever one dev as Kim` for an ordinary user. A group can grant a role to every test person listed in it. The app receives the resulting roles. The groups stay in the local gateway.

Use unique names starting with an ASCII letter, then letters, digits or hyphens, up to 48 characters. One allows 32 additional people and 32 groups within a 16 KiB file. Built-in names are reserved. Symlinks, YAML anchors, duplicate names, unknown roles and missing groups are refused. A change to role names or the local test policy pauses the worker until you restart it or restore the previous policy. A new policy starts as Visitor. The checkout cannot select a person. An install never reads this file. Deployment of additional roles requires a gateway that enforces them.

Workers receive `EVER_APP_ID`, `EVER_APP_URL`, `EVER_ENVIRONMENT`, `EVER_GATEWAY_URL` and the private `EVER` binding. The last of these can read the public key set for this gateway. Use the gateway URL supplied to the worker, never an address taken from the incoming identity.

```js
const response = await env.EVER.fetch(
  new Request(env.EVER_GATEWAY_URL + "/.well-known/ever-apps/jwks.json")
)
if (!response.ok) throw new Error("Gateway keys unavailable")
const { keys } = await response.json()
```

This retrieves public keys only. Before using identity claims check the signature, key id, algorithm (`ES256`), type (`ever-identity+jwt`), issuer, audience (`app:<app id>:<environment>`) and validity times. Each gateway run has its own signing key. Installed workers use environment `development` and cannot see the development folder's selection.

Signed workers use the same `ever one install URL` and `ever one app run NAME` commands. Verification, listing and saving with `--no-run` work without the runtime. The shared package format requires ASCII JavaScript. Enable ASCII output in your bundler for strings containing non-ASCII characters. Only run code from publishers you trust. A valid signature identifies a publisher. It cannot certify what a program does.

One builds its own runtime configuration. It supplies the modules and a private Unix listener inside an isolated environment, with no inherited application credentials, project directory or external networking. The browser only connects to the loopback gateway. The gateway restricts browser content to the same origin and filters worker response headers. This preview supports up to 256 JavaScript modules totaling 10 MiB. External service bindings, custom limits, external calls, redirects, cookies and login flows need a different profile. The local process runs without a cloud account and does not activate a Cloudflare version.

### Check worker settings without displaying values

For a worker you trust, add `env` under `spec` in `.works/works.yml`. Use a fixed value for public text. Declare a prompt for each private input.

```yaml
  env:
    - name: GREETING
      value: Hello
    - name: SAMPLE_TOKEN
      secret: true
      prompt:
        description: A disposable value for the local demo
        required: true
```

From the App folder, run `ever one status --local`. This offline check reports `GREETING  set` and `SAMPLE_TOKEN  missing` until you supply the input. Required values must be present for `app check --local`, `dev` and `dev test`. An optional input with `required: false` can stay missing. Use `--json` for `settings` and `settingsComplete`. Neither output includes values.

Use a Git checkout on the Linux filesystem, including a WSL home directory. If you chose `--no-git`, run `git init` first. The starter ignores `.ever/`. For an existing project, add that line to `.gitignore` and check `git check-ignore .ever/secrets.env`. To supply a disposable value from a private file outside your project, run these commands from the App folder.

```sh
ever one dev settings list
ever one dev settings set SAMPLE_TOKEN --stdin < "$HOME/.config/notes-demo-token"
ever one status --local
```

The example assumes you already have the test value in that private file. The command reads one line of redirected input. It refuses to echo an interactive terminal entry. To remove an input, use `ever one dev settings clear SAMPLE_TOKEN`. This pauses the preview when the value is required. Supplying it again resumes the preview. Only prompted settings are editable here. Fixed values belong in the document. Use `--json` on any of the three settings commands for automation.

You can also edit the file directly. Create a private file without overwriting an existing one.

```sh
mkdir -p .ever
(umask 077 && touch .ever/secrets.env)
chmod 600 .ever/secrets.env
```

In an editor, enter a line such as `SAMPLE_TOKEN=disposable-demo-value`. Each value is the literal text after the first equals sign. Spaces, quotes, dollar signs and trailing comments stay in the value. Lines starting with `#` and blank lines are ignored. Use UTF-8, at most 8 KiB per value and 64 KiB for the file. The file must have one link, belong to you and stay private. If Git tracks it, run `git rm --cached -- .ever/secrets.env` and rotate any credentials previously committed.

Run `ever one dev`. Worker code can now read `env.GREETING` and `env.SAMPLE_TOKEN`. Use test values only. The worker can reveal them in its responses or store them in its development database. The CLI ignores shell variables and ordinary `.env` files for these bindings. A running preview reloads a replacement value and pauses on invalid input. Restart after changing the list of private bindings.

Only runtime text and ungrouped prompted secrets are supported here. The file stays outside packages and uploads. The signed document carries declarations and fixed text. Installing a release with these requirements still needs a host that can supply its settings.

### Keep data while developing a worker

In the worker starter, add a store under `spec` in `.works/works.yml`, alongside `runtime`.

```yaml
  needs:
    - name: private-notes
      type: keyValue
      consistency: strong
```

Restart `ever one dev`. Use `env.PRIVATE_NOTES` in the worker's request handler. The store belongs to the App, so all test people see the same data. The App must enforce any per-person access rules.

```js
const notes = env.PRIVATE_NOTES
const current = await notes.getWithMetadata("welcome")
if (current.value === null) {
  try {
    await notes.put("welcome", "Hello", { ifVersion: 0, metadata: { language: "en" } })
  } catch (error) {
    if (error.status !== 409) throw error
  }
}
return Response.json(await notes.getWithMetadata("welcome"))
```

A missing key reads as `null`. Use `ifVersion: 0` to create only, or pass the previous version to replace only that revision. A stale write returns 409. Set `expirationTtl` in seconds or `expiration` as a Unix timestamp, at least 60 seconds ahead. Read text, JSON, bytes or a stream with `get(key, { type })` using `text`, `json`, `arrayBuffer` or `stream`. `getMany(keys)` returns a Map. `list({ prefix, limit, cursor })` returns keys in order, a continuation cursor and `list_complete`. Remove an entry with `delete(key)`.

The development profile reads from SQLite for both consistency settings. Values survive reload and restart. A changed store declaration pauses the preview until you restart or restore the original declaration. The database is a private, unencrypted file under `~/.ever/dev/gateways/`, separate for each folder and App name. Use test data only. Another checkout starts empty. No data goes in the release. Installation still requires a target that supports the declared needs.

Use up to 32 stores. A key can hold 512 UTF-8 bytes, a value 1 MiB and JSON metadata 1,024 bytes. One list page holds up to 1,000 keys. Read up to 100 keys per batch. Each store accepts 1,000 operations a second, with at most eight requests in progress across the App. New databases allow 16,384 SQLite pages including indexes.

### Use a SQLite table in a worker

On Linux x86-64, add a SQL need to `spec` in `.works/works.yml`. If you already have a `needs` list, append the entry to it.

```yaml
  needs:
    - name: db
      type: sql
      engines: [sqlite]
      migrations:
        dir: migrations
```

Create `migrations/0001_notes.sql` at the project root.

```sql
-- ever: expand
CREATE TABLE notes (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
```

In a worker handler, use the binding for that name. Bind values separately from SQL text. This example writes one note and returns the list in one transaction.

```js
const add = env.DB.prepare("INSERT INTO notes(label) VALUES (?1)")
const list = env.DB.prepare("SELECT id, label FROM notes ORDER BY id")
const [, page] = await env.DB.batch([add.bind("Buy coffee"), list])
return Response.json(page.results)
```

Use `run()` for a single write, `all()` for a result page and `first()` for one row or `null`. Pass a column name to `first("label")` for one value. Use text, safe numbers, booleans or null as parameters. Only return text, safe numbers or null. Use distinct column aliases. Queries cannot change the schema, open another database, access migration history or load extensions.

Start with `ever one dev test` to check the schema on empty data. Then run `ever one dev`. Each database belongs to the folder, App and binding. Its unencrypted file lives under `~/.ever/dev/gateways/` and survives a restart. Use test data. Editing a migration pauses the preview. Restore the original file and append a new one, then restart. One checks the hashes of applied files and runs the new files together in a transaction for that database.

Use a flat directory of up to 128 ASCII filenames ending in `.sql`, in byte order. Give each a number with leading zeros. Each file holds one UTF-8 `CREATE TABLE` or `CREATE INDEX` statement of at most 64 KiB. Only additive migrations are supported. Each database allows 4,096 pages. A request can contain up to 32 prepared statements, each with up to 100 parameters. Limit each result to 1,000 rows and each request and response to 1 MiB. A failed statement cancels the batch.

When you run `ever one app check --local` or `ever one app pack` on Linux x86-64, One checks the whole migration sequence against an empty memory database. The signed release contains the SQL files, never the database. Run `ever one app verify` with `--json` to see the ordered paths, sizes, phases and digests under `migrations`. For example, `db/0001_notes.sql` belongs to the `db` binding. The installer refuses this release until it can review and apply the database changes on the chosen target. The CI example below requires a successful install plan and will stop for such a release.

### Describe an HTTP operation for review

For a worker, put `openapi.yml` at the project root and add this block under `spec` in the App document.

```yaml
  tools:
    openapi: openapi.yml
    include: [listNotes]
```

Name an operation with `operationId: listNotes` and supply a description or summary. Give it one successful response and a JSON schema when returning a body. Use ordinary App paths, JSON bodies, and operation-level parameters in the path, query or headers. Parameter names must be distinct across locations. Keep credentials and routing headers out of inputs. Use only references to components in the same file.

The development profile reads OpenAPI 3.0 and 3.1 as YAML or JSON with integer numbers. It supports GET, HEAD, POST, PUT, PATCH and DELETE. GET and HEAD without a body are read operations. DELETE is destructive. Other calls count as writes. `x-ever-effect` can only increase the effect. The preview refuses remote servers, security overrides, callbacks, unsupported path options, more than 200 tools, schemas over 64 KiB or deeper than 12 levels, and files over 256 KiB.

Check the App with `ever one app check --local`. Test the HTTP route with the appropriate person through `ever one dev test`. After signing, `ever one app verify` with `--json` shows `tools` with each name, effect and hash. An operation named `listNotes` in the App `paper` becomes `paper__listNotes`. Any change in its description, input, output, effect, method, path or name changes its hash.

The preview does not open an MCP endpoint. An agent still needs a gateway grant. The installer refuses a package that needs tool review.

### Test against empty development data

Run `ever one dev test` from the App folder. It takes a snapshot, starts a separate gateway, checks that `GET /` succeeds and shuts down. A worker starts as Visitor with a fresh issuer and empty in-memory stores. Your running preview keeps its address, data and selected person.

```sh
ever one dev test --json
ever one dev test --as Ana
ever one dev test --as Ben -- node tests/member.mjs
```

The last example runs a test program you supply instead of the default request. It receives `EVER_APP_URL` and `EVER_ENVIRONMENT=local`. Use a client that resolves `.localhost` to loopback. Only use trusted programs after `--`. They run on your computer in the App folder, outside the worker sandbox. One passes a small set of system variables and starts the program directly. It never picks a test command from the App document.

The CLI returns the test program's exit code. For a machine-readable result, place `--json` before `--`. This suppresses the child program's standard output. Standard error remains available for diagnostics. A static App has no test people.

### Inspect test mail without sending it

A worker preview can collect plain text in memory. Add `mail: {sends: true}` under `spec` and restart `ever one dev`. Use the test people link printed in the terminal to open **Test mail**. Refresh the messages after exercising the App. The list belongs to that preview, survives code reloads and starts empty on the next run. Treat the link as private.

From trusted worker code, submit a test message through the private binding.

```js
const response = await env.EVER.fetch(env.EVER_GATEWAY_URL + '/v1/mail', {
  method: 'POST',
  headers: { 'Content-Type': 'application/json' },
  body: JSON.stringify({
    to: ['ana@example.invalid'],
    subject: 'Notebook shared',
    text: 'Open your test notebook.'
  })
})
```

A successful capture returns HTTP 202 and `{"status":"captured","delivered":false}`. Use one to twenty test addresses at `example.invalid`. The limit is 16 KiB per JSON request, 256 bytes for the subject and 100 messages per run. Use disposable content. No sender overrides, attachments, HTML, external recipients or real delivery are supported. `dev test` gets its own empty outbox. The capability report still warns that the target has no mail provider. Installation of an App with this requirement stays disabled on this profile.

### Inspect a worker’s events

Declare outgoing events under `spec` in `.works/works.yml`.

```yaml
  events:
    emits:
      - name: note.created
        schema: ./events/note.created.json
```

Save the schema at `events/note.created.json` relative to the App root. Only ordinary local files are read.

```json
{
  "type": "object",
  "required": ["title", "revision"],
  "additionalProperties": false,
  "properties": {
    "title": {"type": "string", "minLength": 1},
    "revision": {"type": "integer", "minimum": 1}
  }
}
```

Run `ever one app check --local` and start `ever one dev`. In the worker, send a JSON request over its private binding.

```js
const reply = await env.EVER.fetch(env.EVER_GATEWAY_URL + '/v1/events', {
  method: 'POST',
  headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({
    name: 'note.created',
    id: crypto.randomUUID(),
    time: new Date().toISOString(),
    data: {title: 'Test notebook', revision: 1}
  })
})
```

HTTP 202 with `{"status":"captured","delivered":false}` means the worker submitted a valid event. Open the private test people link from the terminal, then choose **Refresh events**. The newest event appears first. Only the operator page can read that list. Events stay in memory for the preview lifetime. `dev test` starts with a separate empty list. Restart after changing a declaration or schema.

The local profile accepts up to 32 names with one JSON schema per name. Use a single root type. The supported subset includes properties, required fields, a boolean `additionalProperties`, array items, size and numeric bounds, string enums and simple constants. References, patterns, other keywords and duplicate object keys are refused. Each schema may contain up to 16 KiB and 512 JSON values. Requests allow 64 KiB and 1,024 values. Both allow 16 levels of nesting. Use a visible ASCII identifier up to 128 characters and an RFC 3339 timestamp. Invalid events return 400, oversized requests return 413 and further requests after 100 accepted events return 429.

No subscription, delivery, retry or service grant is created. `app pack` refuses event declarations until the release format can bind the schemas.

### Exercise model calls without a provider

A worker in `ever one dev` can test the chat API offline. Under `spec` in the App document declare only the model classes you need.

```yaml
ai:
  classes:
    - name: chat
      purpose: Test the local conversation
```

Inside the worker call the private binding. This example asks for a regular answer.

```js
const response = await env.EVER.fetch(env.EVER_GATEWAY_URL + "/v1/ai/chat/completions", {
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({ model: "chat", messages: [{ role: "user", content: "Hello" }] })
})
```

The local fixture echoes the final user text. Set `stream: true` to test a server-sent event stream. Include `#tool` and a function definition to receive a request to call the first named function. The fixture never executes it. Use `GET /v1/ai/models` to list the declared classes. This profile accepts `chat`, `fast` and `reasoning` with request bodies up to 64 KiB. It makes no provider calls, consumes no credits and simulates no other model classes. Installed releases that require a model still need a service grant and a compatible target.

### Serve a frontend with a worker

Keep the public files separate from the JavaScript modules. In the worker starter add the following block under `spec.runtime.worker`, alongside `entry`, and put the browser build under `public/`.

```yaml
assets:
  dir: public
  notFound: none
  runWorkerFirst:
    - /api/*
```

With this configuration, a GET or HEAD for a matching file serves that file. A directory path ending in a slash looks for `index.html`. The app worker handles missing files, other methods and every request under `/api/`. The worker itself can call `env.ASSETS.fetch(request)` to read a public file, even on a worker-first route. For a single-page app set `notFound: index`. A value of `404` returns the optional `404.html` with that status. List all paths that must reach app code before either fallback.

This local profile accepts up to 4,096 asset files totaling 10 MiB. Use at most 100 exact paths or trailing `/*` patterns. The dev server reloads files and modules together. An installed release keeps its signed snapshot across restarts.

## Work offline or with a coding agent

All three starters include a short `AGENTS.md`. These commands work without an account, provider or AI service.

```sh
ever one app guide show
ever one app guide check
ever one app guide write
ever one prompt build --idea "A team checklist"
ever one prompt setup
```

`show` reads the installed `@ever-co/app-sdk` guide from `node_modules` and checks its version against the package metadata. For an SDK that includes guidance, use `ever one app guide show --topic identity` to open a topic. It reads files only. It never imports JavaScript or invokes the package manager. In folders without that package, `show` prints the CLI's bundled guide. Use `--bundled` to inspect the CLI fallback without inspecting a project.

`check` validates the project's `AGENTS.md` before CI runs the app. Keep this file within 150 lines. Use inline Markdown links to project files such as `[Overview](README.md)`. This offline check supports plain relative file paths without spaces, anchors, external URLs or symlinks. The installed SDK directory alone can link into this project's local pnpm store. An App can link to `node_modules/@ever-co/app-sdk/agents/authoring.md`. One follows the SDK guide's local topic links and rejects missing topics, an incorrect version marker or links outside that guide. It checks the starter format and does not render general Markdown. Add `--dir PATH` and `--json` to `check` or `write` for automation.

With an installed SDK, `write` checks the SDK guidance in place and leaves the project unchanged. Without that package, `write` saves a local copy in `.ever/agents/authoring.md`. It never overwrites different content. If the file exists, `check` also compares it with this version of the CLI. Keep edits separately when refreshing it. An app with an SDK should follow the guidance for its exact SDK version.

`prompt build` prints a request you can review and give to a coding agent. Omit `--idea` or give a short non-confidential phrase. The prompt asks for local tests and stops before any new grant, signing or deployment. The command itself launches no agent and reads no app or workspace configuration. `ever one prompt setup` prints a separate checklist for getting a first App running. It separates local checks from owner decisions about trust, hosting, DNS, access and billing.

## Publish the app

```sh
ever one app check
ever one app keygen --out ../paper-publisher.der
```

Edit `public/index.html`, check the health file and commit your changes. To adopt a project with an existing `public/` folder, run `ever one app init --name paper` at its root instead of creating a starter. The shared document is `.works/works.yml`. Review the output folder before signing. Keep the private key outside the repository. Distribute only the public PEM. To enable the first-run prompt, commit the **public** key as `publisher.pem` at the repository root before tagging. Share its DER SHA-256 fingerprint separately. Keep the private key out of the repository.

```sh
ever one app pack --repository https://github.com/OWNER/REPOSITORY \
  --tag v1.0.0 --commit "$(git rev-parse HEAD)" --key ../paper-publisher.der
```

Check the package before sharing it. `app verify --publisher-key` validates the signature and package entirely offline. You can use `--json` on pack, verify and publish.

```sh
ever one app verify https://github.com/OWNER/REPOSITORY \
  --publisher-key ../paper-publisher.pem --json

ever one app publish https://github.com/OWNER/REPOSITORY \
  --publisher-key ../paper-publisher.pem --dry-run --json
```

For automated upload, create a public GitHub release on the signed commit with the same tag. Review the dry run. For an existing mutable release, repeat the publish command with `--yes` in place of `--dry-run`, with `GH_TOKEN` set by your CI secret store for the destination repository. The command checks the tag and signed commit, refuses redirects and never replaces an asset. Repeating an identical upload reports `unchanged`. Publishing uses anonymous GitHub metadata reads and needs no One login. For [immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases), attach `ever-app-release.json` to the draft before publishing.

The release asset must be named `ever-app-release.json`. The file contains a signed package and prebuilt outputs. The publisher supplies the commit. Signing does not prove that the build came from that commit. The installer accepts up to 64 MiB decoded and 96 MiB of attachment bytes. This version packages one runtime form at a time. Worker packaging expects prebuilt modules in a dedicated folder. Container packaging needs `--image registry.example.com/owner/name@sha256:…`.

### Publish and install by registry digest

You can distribute the same signed App through an OCI registry. The GitHub URL names the source the publisher signed. When you select a registry, the commands below contact only that registry. They need no GitHub release, catalog entry, One account or local Docker daemon.

After packing, review the destination, package digest and signature digest. The first command works offline. The second uploads the package and reads it back.

```sh
SOURCE=https://github.com/acme/paper
REGISTRY=registry.example.com/acme/paper
KEY=../paper-publisher.pem

ever one app publish "$SOURCE" --registry "$REGISTRY" --publisher-key "$KEY" --dry-run --json
ever one app publish "$SOURCE" --registry "$REGISTRY" --publisher-key "$KEY" --yes --json
```

For installation, obtain the publisher's public key independently. Set `PACKAGE` to the complete `sha256:…` value of `package` from the reviewed publication. The registry name takes a host and repository path without a scheme, tag or digest.

```sh
ever one app verify "$SOURCE" --registry "$REGISTRY" --digest "$PACKAGE" --publisher-key "$KEY" --json
ever one install "$SOURCE" --registry "$REGISTRY" --digest "$PACKAGE" --publisher-key "$KEY"
```

If several signatures match, add `--signature-digest "$SIGNATURE"` using the full `signatureDigest` of the chosen publication. A URL ending in `/releases/tag/VERSION` also requires the signed tag to match. For a local copy you can reopen offline, add `--remember-publisher --no-run` and then use `ever one app run paper`. Updates by name still look on GitHub. Repeat the registry install with the new approved digest to select a registry release.

Access defaults to anonymous. For private access supply `--registry-grant-file /private/grant.json` with a current One `RegistryGrant` for exactly that host and repository. It must expire within an hour. Use a pull grant to verify or install, and a pull and push grant to publish. Keep it outside the checkout with mode `0600` on Unix. The CLI does not consult the Docker credential store, project settings or `GH_TOKEN`. Use HTTPS registries with same-origin uploads, downloads and authentication. Only loopback registries can use HTTP.

One stores the original S6 manifest and each part by digest and attaches a small signature referring to that manifest. Registries with the referrers API need no tags. On other registries One appends the signature descriptor to the standard `sha256-HEX` discovery index. It refuses to overwrite an unrelated object there. Serialize publishers for the same package if the registry ignores conditional writes. Keep the two digests and any discovery index in the registry's retention policy. A failed upload may leave untagged content. Retry with the same original attachment. Success requires signature discovery, verification of all parts and byte-for-byte reconstruction. Publication does not supply runtime services, push a referenced container image or grant deployment rights.

### Include signed packing records

If you want a reviewable inventory, ask the packer for a second file. Keep both output files outside your build output. Using the source, registry and public key from the previous section, pack into fresh files and check them offline.

```sh
ever one app pack --repository "$SOURCE" --commit "$(git rev-parse HEAD)" --tag v1.0.0 \
  --key ../paper-publisher.der --out ../paper.json --records-out ../paper-records.json
ever one app verify "$SOURCE" --publisher-key "$KEY" --release-file ../paper.json \
  --records-file ../paper-records.json --json
ever one app publish "$SOURCE" --registry "$REGISTRY" --publisher-key "$KEY" \
  --release-file ../paper.json --records-file ../paper-records.json --dry-run --json
```

Review the destination and file contents, then replace `--dry-run` with `--yes` to publish them together. To retrieve a verified copy, set `PACKAGE` and `SIGNATURE` from that publication.

```sh
ever one app verify "$SOURCE" --publisher-key "$KEY" --registry "$REGISTRY" \
  --digest "$PACKAGE" --signature-digest "$SIGNATURE" --require-records \
  --records-out received-records.json --json
```

One checks the publisher signature and rebuilds the parts and notice inventory from the package. The report lists each part's size and digest, notice count and hashes, source commit, attachment digest, publisher, packaging strategy, packer version and packing times. The downloaded file includes the actual notice text. One refuses to replace an existing file.

Include UTF-8 notice files in the packaged assets or worker files. Supported names include `LICENSE`, `NOTICE`, `licenses.md`, `worker-licenses.md` and `third-party-notices.txt`. A record holds up to 256 notices and 4 MiB of JSON. The web starter generates separate client and worker notices. Review coverage before distributing any App. The records describe prebuilt files and the publisher's stated source. They cannot establish which compiler or dependencies produced those files, inspect an external container image or prove that every dependency's licence is included.

### Check an upgrade before publishing

Save the previously approved signed attachment as `previous.json`. Set `OLD_PACKAGE` to its
trusted `sha256:…` **package** digest from your release record. Keep the candidate in
`ever-app-release.json`. Use the same repository and publisher for both.

```sh
ever one app verify https://github.com/acme/paper \
  --publisher-key ../paper-publisher.pem \
  --previous previous.json --previous-digest "$OLD_PACKAGE" --json
```

This comparison is offline. Read `review.schemaChanges` for retained and additional
migrations per database. A changed, reordered or missing step stops the upgrade with
`migrations_ahead`. Restore the signed history and add a new migration. The comparison
cannot determine which migrations ran on a particular target.

Check `review.toolChanges` for changed hashes and effects, including a changed description
under the same name. `review.serviceChanges` flags a changed definition even if its type
stays the same. The report omits service settings and SQL bodies. Its permission
comparison describes the local development profile. It grants no permissions.
Use the same two flags with `app publish` to check the baseline before contacting GitHub.

### Rehearse a release in CI

Use the [GitHub Actions example](examples/app-release/github-actions.yml) or [GitLab CI example](examples/app-release/gitlab-ci.yml) with [the same Python check](examples/app-release/check-release.py). Put the Python file at `scripts/check-release.py` in your App. These examples use a fresh, trusted Linux x86-64 runner with Git, Python 3, a verified `ever-one` on PATH and, for workers, the packaged runtime and Bubblewrap. Use a disposable runner restricted to reviewed commits. Do not give the job a publisher key or deployment access.

- For GitHub, copy the workflow to `.github/workflows/check-app.yml`. Configure the runner label `one-app-preview` and dispatch it on a reviewed ref in the App repository.
- For a GitLab mirror, add the job to `.gitlab-ci.yml`. Set `APP_GITHUB_URL` to the canonical public GitHub URL. Run the manual job on a protected ref using a runner tagged `one-app-preview`.

Start with a clean checkout containing the prebuilt static files or worker modules. The helper checks the commit, validates the local profile and runs a separate gateway test. It creates a temporary signing key, packages the App twice at the trial tag `v0.0.0`, compares the package digests and verifies both offline install plans. It uploads nothing. Use your own trusted publisher and the real release tag for distribution.

## Approve a publisher for private releases

A URL install on your computer needs no workspace or catalogue entry. Remembering a key there affects only your local installs. Workspace approval is a separate step for the private deployment controller.

1. In the One console, check the selected workspace and open **App publishers** under Team (`/settings/app-publishers`). Viewing the list requires `app-document:read`.
2. Choose **Approve a publisher**. Enter a recognizable name and paste only the P-256 public key from `publisher.pem`. Obtain the full SHA-256 fingerprint independently from the publisher. Use HTTPS or a loopback address so the browser can compare the key and fingerprint before sending anything.
3. Set the start and end dates in UTC. Approval starts at midnight on the start date and stops at midnight **as the end date begins**. Review the saved fingerprint and dates.

Approval and withdrawal require a human browser session with `app-document:sign_trust`. A CLI key cannot make this decision. The controller checks the publisher again when confirming, staging and publishing a private release. App permissions and the deployment decision still require their own checks. The public deployment commands below do not offer a private rollout yet.

Choose **Withdraw** beside an approved or scheduled publisher and confirm the fingerprint to stop future use of that key in this workspace. Running Apps continue. Expired and withdrawn keys stay in the history. To approve the publisher again, use a new key and verify its fingerprint independently.

### Check a public GitHub release against the workspace

Replace `WORKSPACE_ID` with the 26-character ID of the workspace associated with your One connection (`ONE_URL` and `ONE_API_KEY`). The publisher must have a current approval there and a public `publisher.pem` at the release tag. The repository can be outside the catalogue.

```sh
ever one app verify https://github.com/OWNER/REPOSITORY --workspace WORKSPACE_ID
```

Append `/releases/tag/v1.0.0` to check a particular release. Add `--digest sha256:…` to require an exact package. The CLI downloads the public attachment and tagged public key, checks that they match, then sends the public attachment and expected identity to your One server. One uses the selected workspace’s approved key to check the original bytes. The result must match the CLI’s repository, tag, document, publisher, commit, attachment and package. A successful check reports the workspace. It does not install the App, remember a key or grant permissions.

This optional check accepts public attachments up to 1 MiB and requires `app-document:read`. For larger attachments, local files or comparisons, use the offline `--publisher-key` form. The workspace command never reads a release file from your computer. An expired or withdrawn publisher fails the next workspace check even when a local install still works.

### Use a team-approved publisher for one local launch

If your team has already checked the publisher, you can explicitly use that workspace’s decision for a single install. Run this with the same One connection and workspace ID as the verification step.

```sh
ever one install https://github.com/OWNER/REPOSITORY --publisher-workspace WORKSPACE_ID
```

This checks the exact public attachment with One and then launches a compatible App on your computer. Each call checks the workspace again. A withdrawn approval, a conflicting locally pinned publisher or an unavailable workspace stops the install. One never falls back to another publisher. The usual local restrictions on runtime support and permissions apply.

Use `--dry-run` to review first. With `--no-run`, the CLI saves the signed file and prints the command to check and launch this exact version later. Neither choice changes a remembered key or selects a new version of an existing local App. You cannot combine this mode with target placement, a local release file or a separate publisher choice.

### Review a private container in development

This is an opt-in controller API. It requires the App gateway, App document and deployment plugins, a running worker, an approved publisher and a workspace registry connection. An operator must already have enrolled the gateway, reserved the App's generated hostname and created a development resource with the signed App name. Use a single healthy workspace node or attached Kubernetes target. This first installation supports one private container without services, migrations, pools or placement constraints.

Configure `deployments.private_app_gateways` on the server. Each entry has a `package_repository` such as `registry.example.com/org/notes` and an `installation` with the gateway's enrolled `wish`, pinned `image`, control plane `owner` and target `settings`. For `kind: node`, supply its dedicated home subject. For `kind: kubernetes`, supply the approved bridge, control host, Secret name, ingress controller namespace and labels, proxy networks and listener. Use the existing installation's values. Never take gateway configuration or registry credentials from an App. The default list is empty. Duplicate matches are refused.

For a container already published to the workspace's registry, set `ONE_URL` and `ONE_API_KEY` and use the exact package digest from the publisher. Use an independently verified public key for the CLI. You can paste a repository URL or a tagged release URL, including an App outside the catalogue.

```sh
ever one install https://github.com/OWNER/REPOSITORY \
  --registry registry.example.com/org/notes --digest "$PACKAGE_DIGEST" \
  --publisher-key ../publisher.pem --private-workspace "$WORKSPACE_ID" \
  --resource "$RESOURCE_ID" --dry-run --json
```

Check the workspace, resource, target, tag, image and publisher. For a private registry add `--registry-grant-file` with a current pull grant. Select `--signature-digest` if several signatures match. The CLI keeps the grant local and sends the verified references to One. The server verifies the release again with its own registry connection and team-approved key.

Repeat with `--approve-plan "$PLAN"` in place of `--dry-run` to queue the reviewed request. Without either flag this command also just plans. An exact retry returns the original deployment ID, even after activation. A `requested` response is a receipt. Follow the remaining browser and rights checks. No resource is created and no publisher is remembered locally.

#### Confirm in the console

1. Sign in with the requesting account and select the same workspace. In **Deployments**, open the deployment ID from the receipt. An environment rule can require approval before the placement is available.
2. During deployment choose **Review placement**. Check the host, tagged source, target, gateway and image. Expand the details to inspect the requested access and package. Paste the publisher fingerprint from your verified plan and choose **Confirm placement**. Keep the session active. Reopening this review in the same session offers **Withdraw confirmation** while the deployment is pending. Withdrawing stops subsequent checks. It does not undo an action that has completed.
3. In **Approvals**, a gateway manager can open **Review permissions** for an App requesting additional access. Check the resource, gateway, package, signed release and each new permission. Choose **Grant permissions** or **Reject**. Viewing requests needs `approvals:read` and deciding requires `app-gateway:manage` on the environment. The browser decision applies only to the reviewed version and release.
4. Return to the deployment or run `ever one deployments get DEPLOYMENT_ID` to check the outcome. A signed release must pass the gateway and workload checks before it becomes ready.

#### Record which permissions you read

With Studio enabled, the requester can choose **Check access record** in **Review placement**. Review the platform descriptions and any reasons supplied by the App author. Use **Mark as read** to keep a personal record against this App, signed package and placement. If the last sign-in was 15 minutes ago or longer, sign in again and reopen the review. A changed package, deployment, access list or placement needs a new review. This record never gives the App a permission or confirms placement.

#### Use the controller API

1. With `deployments:create` on the resource, POST to `/v1/deployments/resources/{id}/bundle`. Supply `workspace_id`, current `generation`, `target`, the full GitHub release URL ending in `/releases/tag/VERSION` as `source`, and the verified `publisher`, `attachment` and `document` SHA-256 digests. Both `package` and `signature` must be full references of the form `registry.example.com/org/notes@sha256:…` in the configured repository. The server verifies both with the workspace connection.
2. Inspect the returned selection and pinned image. Repeat the request with `approve_plan` equal to the returned `plan` digest. Keep the returned `deployment` ID. The ordinary deployment policy can require approval before placement review.
3. In the requesting account's browser session, POST `workspace_id`, `deployment` and `decision` set to `review` to `/v1/deployments/resources/{id}/bundle/review`. Wait for the deployment to reach the placement step. Check the returned proposal, including its host, gateway and rights. To confirm, send `decision` set to `confirm`, the proposal's `hash` from the response and the independently verified `publisher` digest. The same session can send `revoke` to stop a pending confirmation. A CLI key cannot confirm.
4. Check for a separate gateway rights question. Follow `GET /v1/deployments/{deployment}` to completion. Only `ready` indicates that the controller observed the reviewed release running after gateway acknowledgement.

The equivalent actions are `deployments.bundle` and `deployments.bundle_review`. Include `resource` in their input. The public deployment commands below have a separate approval flow.

## Deploy separately

Use `ever one deploy https://github.com/OWNER/REPOSITORY --plan` to review a trusted **source build**. A missing published attachment never triggers a build.

For a signed, digest-pinned container with explicit public access and no extra service requirements, configure the usual One connection (`ONE_URL` and `ONE_API_KEY`) and run `ever one install URL --publisher-key publisher.pem --target tgt_ID --dry-run`. This checks the signed package and asks One for a deployment plan. Review the plan before running without `--dry-run`. One retains its normal confirmation and target policy checks. A plan alone proves no deployment. Private gateway routing, managed services and worker deployment require separate runtime support.

### Deploy a new folder to a chosen target

Create a static App that explicitly allows public access. Use `--public` only for files intended for everyone. The flag changes the App document. It never uploads anything. To adopt a prebuilt site instead, run `ever one app init --public` in its folder and make sure `.ever/` is ignored.

```sh
ever one app new notebook --public --no-git
cd ./notebook
ever one deploy
ever one status
```

In a terminal, enter `new` to choose an existing App project and healthy workspace target. To limit the choices to a server group, enter `new west` with your group's name. Select the numbered project and target. Even a single choice needs your input. A blank answer cancels. Review the project, target, development environment, plan hash and exposure. A node can be public. The default Kubernetes and GitOps Service is internal to the cluster. Answer `yes` to proceed. If you already have a matching resource, give its `res_…` ID at the first prompt to link it instead.

The picker uses the workspace of the current One connection. It never creates a project, buys capacity or changes a private app to public. For terminals without interaction, large lists or scripted deployments, specify the destination directly.

```sh
ever one deploy --app-project example --target tgt_ID --plan
ever one deploy --app-project example --target tgt_ID
```

Supply the slug of an existing One App project and a target in that workspace. Review the project, development environment, target and network exposure before confirming. For automation, use `--plan --json`, review the result and pass its exact `--approve-plan sha256:…` on the next call. A different file, target or setting requires a new plan. One creates the resource and records a link on this machine. A subsequent `ever one deploy` in the same folder uses that link. If the resource already exists with different settings, inspect it and link it explicitly. The existing `deploy --project` command for Zero keeps its original meaning.

### Choose a server from your fleet

`ever one app targets` lists healthy workspace nodes, Kubernetes clusters and GitOps targets visible to you. Add `--server-group` to narrow the list to nodes in a saved [One server group](platform/compute.md). The list omits account configuration. Check the actual plan for compatibility and exposure.

```sh
ever one app targets --server-group west
ever one deploy --app-project example --server-group west --plan
ever one install https://github.com/acme/notes --publisher-key publisher.pem \
  --project example --server-group west --target tgt_ID --dry-run
```

With a single matching healthy node you can omit `--target`. With several matches, pick one explicitly. The group is a placement constraint on that node. One checks membership, selector and group policy again before deployment. An ambiguous selection, changed policy or lost membership stops the operation. The release runs on one server. This command does not create a pool or distribute replicas.

### Deploy a signed static release

For a public static release you can name the project and target together. One plans a web process on port 8080 and a resource in the project's unprotected development environment. A node gets a public HTTP route. Kubernetes and GitOps get a cluster-internal Service without ingress. For an external route, configure a resource with explicit hosts and the required network policy, then select that resource directly. The plan lists configured hosts. Workload readiness does not establish public reachability. Select a healthy workspace node, a Kubernetes cluster or a GitOps target. The target needs a working builder, registry and workload adapter. GitOps needs an observer for readiness.

For a workspace GitOps target, use the flat layout. Review the repository, branch, path, controller, automatic merge setting and observer in the plan. Automatic merge may deploy changes immediately. One checks the selected target again before creating a resource, uploading files and starting the rollout. A different connection, target configuration or observer invalidates the plan. Linked deployments also check these settings. The managed fleet layout has its own approval and delivery workflow.

```sh
ever one install https://github.com/OWNER/REPOSITORY --publisher-key publisher.pem \
  --project my-project --target tgt_ID --dry-run --json
```

Check the proposed resource, public exposure and package. Repeat without `--dry-run --json` to confirm interactively or supply the returned `planHash` with `--approve-plan` in automation. The release must explicitly allow public access. One does not create projects, buy capacity or use a platform target automatically. If a custom resource already has that name, inspect it and select it explicitly.

### Install signed files on an existing resource

You can select a One resource directly, from any directory. The resource must meet the static deployment requirements below. The signed document must explicitly allow public access. A release that omits its access policy, including the example above, stays local.

```sh
ever one install https://github.com/OWNER/REPOSITORY --publisher-key publisher.pem \
  --resource res_ID --dry-run --json
```

Check the publisher, package, target and generation. Run the same command without `--dry-run --json` to confirm interactively. For automation replace `--dry-run` with `--approve-plan sha256:…` using the returned `planHash`. A changed release, resource generation or placement requires another review. The upload uses the authenticated document and assets from the release. Files in the working directory never enter this archive.

### Deploy a folder to an existing resource

Use this route only if your static files are intended for public access. Keep the starter private otherwise. Set `spec.access.default` to `public` in `.works/works.yml` and check the files in `public/`. Configure `ONE_URL` and `ONE_API_KEY` for your platform. Choose an existing non-production App resource with the same name and a target placement. Its build strategy must be `static`, with output directory `public`, no custom commands and no Git or image source.

```sh
ever one link res_ID
ever one deploy --plan
ever one deploy
ever one status
```

The link lives in the ignored `.ever/link.json` and needs approval on each computer and in each folder. A new interactive deploy can ask for the resource ID. A changed placement or configuration stops the deploy. Review the change before moving the old link aside and linking again.

The plan checks the resource and calculates a content digest without uploading. Review the destination before confirming the upload. In automation `--yes` confirms the plan for the linked destination. Only the checked document and public assets enter the archive. One validates it and updates the resource source if its generation still matches. One then asks its deployment pipeline to build that upload at that generation. The same rules apply to signed installations with `--resource`. A repeat with the same content and generation checks the previous deployment. It does not queue a duplicate.

New static resources include a readiness probe for `GET /` on the HTTP port. Every supported static release supplies an index page. Existing resources keep their current probes. If an earlier resource has different settings, inspect it and choose it explicitly with `--resource`.

You need a server with upload support in both the build controller and the builder. Keep the build executor's network path to storage or the platform available. One waits up to five minutes for the deployment. Success requires a ready deployment, its current release and the requested generation running. Follow the printed deployment ID with `ever one deployments get dpl_ID` for longer rollouts. A pending approval exits 6. A failed, unconfirmed or unobserved deployment does not return success. If the server accepted the source but did not confirm the rollout, One reports `source_updated` and exits 1. Inspect the resource before trying again.

### Check deployment status

Run `ever one status` in the linked folder. Use `ever one status --all` from any folder to list visible base App resources across App projects in the current workspace. Add `--json` to either command for scripts. Workspace status needs project and resource read access. The response flags a project that reaches the 500-resource listing limit. Deployment history needs separate read access and appears as `unavailable` if it cannot be read.

`configuredHosts` comes from explicit resource routes. Check public reachability separately. `ready` requires a current release ID, a running resource and a matching observed generation. `lastDeployment` and `lastState` report the most recent visible deployment, which may have failed while the previous release stayed ready. Inspect the suggested deployment before retrying. Exit 0 means no detected issue, 1 means attention is needed and 2 means the resource check could not complete.

## Workspace rollback history

One keeps the latest 50 releases per resource and the current release. For Apps it also keeps the ten most recent distinct releases that became current in that environment. A failed stage cannot displace a working version from those ten slots. Going back to an older version moves it to the front of the live history. The API at `GET /v1/resources/{id}/releases` lists the combined set in creation order, newest first.

On upgrade, One can establish only which version is current. The history grows with subsequent switches. The registry protects the images and any immutable package reference recorded on each retained release. A reference alone does not establish that the package is signed or that a rollback is compatible with current data. Local `ever one app versions` reads a separate history on this computer.

## Verify the CLI

From the repository root, `python3 scripts/test-app-draft.py /path/to/ever-one` compares draft results with the existing detector fixtures and expected Dockerfiles. Add `--router /path/to/ever` and put the directory containing the matching One executable on PATH to exercise the router.


Use `python3 scripts/test-app-guide.py /path/to/ever-one --router /path/to/ever` on Linux to check both starter guides, dead links, preservation of edits, the printed build instructions and the local preview. Add `--sdk PATH` with an unpacked SDK directory to check the packaged guide.

From the repository root, run `python3 scripts/test-app-install.py /path/to/ever-one --router /path/to/ever`. The test uses an isolated home, a disposable publisher, a loopback browser endpoint and a local deployment API fixture. It needs no cloud credentials. Use `scripts/test-app-dev.py` with the same arguments to exercise the development gateway, file refresh and clean shutdown. Run `scripts/test-app-link.py` the same way with `zstd` available to inspect the archive and check placement, approval, status and repeat uploads. On Linux with the PostgreSQL server tools on PATH, run `scripts/test-app-link-server.py` as an ordinary user for the real control plane. It starts a disposable database and One server with a test target and inspects the normalized archives in storage.

On Linux with unprivileged user and network namespaces and `bwrap`, run `python3 scripts/test-static-upload-runtime.py /path/to/ever-one` for the same server scenario plus the build and HTTP checks. This test passes four normalized archives through the real checkout and static detection code. It intercepts BuildKit at image export, verifies the generated recipe and runs One's static server in an isolated network namespace. A successful result here still needs a container build and target test.

For the worker test, run `python3 scripts/test-app-worker.py /path/to/ever-one /path/to/workerd --router /path/to/ever`. It checks starter responses, module reload, invalid edits, isolated execution, signed test people with the gateway public keys, origin checks, local release signing and offline launch.

Add `--sql` for the worker database checks, `--stores` for key-value storage or `--tools` for the signed OpenAPI list and its independently computed hash.

To check the TypeScript App SDK in the worker, build `@ever-co/app-sdk` in its workspace and bundle its `dist/index.js` entry with `esbuild --bundle --platform=neutral --format=esm --target=es2023 --outfile=/tmp/app-sdk.mjs`. Add `--sdk /tmp/app-sdk.mjs` to the worker test command for a separate integration run. It uses `withApp` and `app.requireRole` with the actual gateway binding, switches from Visitor to Ben to Ana, denies cross-site access and verifies that a signed install and offline restart both remain anonymous.

For an SDK build that includes `app.ai(request)`, run the same integration command with `--sdk /tmp/app-sdk.mjs --models`. It exercises `models.list()` and `chat.completions.create()` through the private worker binding. The example uses the local model fixture only, including streaming and simulated tool calls. No provider credentials are needed.

Run `python3 scripts/test-web-starter.py /path/to/ever-one --router /path/to/ever` with Node on PATH and a packaged worker runtime for the editable example. It exercises both creation modes and the three roles without a package install.

To reproduce the web bundle as a maintainer, check out the [pinned modules source](https://github.com/ever-co/modules/tree/27825f606a1deb9befce056e19f4f44af971b39a/starters) and follow its build instructions outside the monorepo. With Python 3.14 or newer run `python scripts/package-app-web.py MODULES_REPO BUILT_APP NEW_DIRECTORY`. Compare the generated manifest and archive against `crates/starters/src/web/`. The builder reads only the listed files and verifies every source against its commit. Inspect the built outputs and notices before accepting a new pin.

For the opt-in public GitHub test, run `python3 scripts/test-public-app-install.py /path/to/ever-one /path/to/publisher.pem --router /path/to/ever`. The test checks the example key fingerprint before use. On Linux with Bubblewrap, add `--prove-offline` to reopen the saved App by name and URL with only the loopback interface available. The first install still needs GitHub. Add `--workspace` to this test with PostgreSQL tools on PATH to check denial before approval, verification of latest and pinned releases and denial after withdrawal in a temporary One workspace.
