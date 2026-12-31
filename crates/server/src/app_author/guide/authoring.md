# Author an App with Ever One

Start with the App document in `.works/works.yml`. It declares the runtime and the rights the app requests. A declaration gives no authority. The installed CLI can validate this file offline.

## Choose a starting point

- Create a static project with `ever one app new notes --no-git`. Change into `notes` and edit `public/index.html`. Use a new directory and leave access private.
- For a prebuilt JavaScript worker, add `--template worker` at creation and edit `dist/index.js`. For local execution on Linux x86-64 or WSL, set `ONE_APP_WORKERD` to an independently trusted absolute workerd path on a host with Bubblewrap.
- To inspect an existing project, run `ever one app draft` before writing a document. Read the detected runtime, output directory and checks. Ask the owner before accepting the proposal with `ever one app init --from-draft` and the printed digest. Keep existing files and use the project's own trusted build.
- For a packaged app from a public repository, use `ever one install URL --dry-run --json` with an independently verified publisher fingerprint or key. A GitHub URL alone does not establish trust. Never approve on behalf of the owner.

## Verify the change

Run `ever one app check`, then `ever one app guide check` and the project's tests. Start `ever one dev`, open the printed loopback address and check the home page and the project's health route (`/health` for the web starter, `/health.json` for the static and worker starters). Check one invalid input and verify the denied path. Test edits and a full restart. Stop the process with Ctrl+C. Report the exact checks and any failures.

### Identity and roles

A worker must verify the identity signature, audience, issuer and time before relying on claims. Use the SDK from the project's locked dependencies when present. Check the required role on the server for each action. Never trust a browser-supplied user name or grant access when verification fails.

Try `ever one dev people` and `ever one dev as Visitor`, then Ben and Ana. Check that the ordinary user cannot take the administrator action. Test the roles declared in the document using the corresponding local test people. These names grant no remote access.

### Data and services

Keep migrations additive first. Make old and new code accept the expanded schema, backfill on test data, verify recovery and only remove the old representation in a separate approved release. Never run destructive changes on shared data while testing. A package that requires migration support must stay blocked until the target can supply it.

Describe each tool's purpose, inputs and side effects. Keep scopes narrow. Enforce limits, require a human decision for privileged operations and report missing services. An offline echo response or simulated tool request proves no live integration. Do not send mail, invoke an external tool or spend provider credits in a local test.

### Secrets and boundaries

Keep private signing keys outside the project. Keep `.ever/secrets.env` ignored and untracked. Do not print secret values or include them in logs, examples, browser assets or packages. Check both the requested origin and effective access. Do not bypass the gateway, accept untrusted redirects or use a desktop bridge without an explicit capability.

## Stop for the owner

Present the changed files, validation results, new rights, data impact, costs, intended target and recovery steps. Stop before any access change, service connection, signing, publishing or deployment. If blocked, report the exact failing check with sensitive values removed, its effect and the smallest decision needed. Never convert a refusal into broader access.
