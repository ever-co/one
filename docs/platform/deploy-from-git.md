---
title: "Deploy from Git"
description: "One command from a Git repository or an image to a running app: detect, plan, confirm, create and follow."
sidebar_position: 14
---

A **deploy flow** takes a Git repository (or an image reference) to a running app in one go. The platform reads the repository, says what it found and what it would make (a project, an environment, a database, the app, its variables, the first deploy), and makes it once you confirm. This page covers deploying and following a flow in the console, the command line and the API.

## In the console

### Deploying a repository

Open **Deploy from a Git repository** from the Overview's getting-started list, from **From a Git repository** on the new project page (`/projects/new`, shown to people with `deploy-flow:create`), from the command palette, or with **Deploy a repository here** on an app project's page, which deploys into that project. It takes the permissions `deploy-flow:read` (to read and plan) and `deploy-flow:create` (to deploy). It has three steps, and nothing is created before the last one.

1. **Repository.** Paste an address (`https://git.example.com/acme/shop`), `host:owner/name` or an image reference, or type a name to search public repositories. The results are a table (the repository, its default branch, its visibility): pick one to fill the field. When several Git hosts here search, pick the one to search; a search that fails says why, with **Try again**. **Continue** reads the repository, which takes at most a minute. A private repository, or one that is not found, needs the Git host that holds it connected first, in the team's Git connections (`/settings/git`). When the host limits reads without an account, the screen says so and links there. When the team has Git connections, **Your repositories** lists what each one can read (filter them by name): **Deploy** reads the one you pick through its connection, so a private repository is read, and push to deploy is on.
2. **Settings, on one screen.** You see what was detected and why, then each setting. The build and start, the port, the variables and the database each name the files that decided them (`index.js: port 3000: …`); the kind, the directory and a file the reading skipped are named under what was detected. **Change** beside what was detected picks how it is built instead: from its Dockerfile (when the directory has one), detected from its language (when the detector finds how to start it), or as a static site (when there is a folder of files to serve: a static framework's build output, or an `index.html`). Only a way that gives a build is offered. The plan reads the repository again for it, so the port and the commands follow (a static site is served on port 8080). Another directory, branch or connection is read afresh, so a way picked for the old one goes with it; one picked that the directory no longer offers shows as not offered, and the detected one can be picked back:
   - where it runs (a target, or the environment's default), and the branch, tag or commit. A target that cannot run this deploy is not offered, and the screen says why (no public address for an app with a port, say: an app with no port has nothing to expose, so it runs anywhere). A target that does not build is offered when the workspace has a builder of its own (a builder node or pool, an attached cluster) or an Ever-managed one: the image is built there and pulled, and the screen says so once it is picked. Another target that builds does not count: it builds for itself only. A target you picked that the next reading finds lacking stays picked, and says what it lacks;
   - the directory, when the repository holds several apps;
   - the build and start commands, and the port;
   - each variable and where its value comes from: you type a value, it is generated, it is the app's own default, it comes from the database, or it is left unset;
   - the database (a new one on the same target, none, or an existing one by its id), with the variables it gives the app, and the address;
   - push to deploy: off, and said why, for a repository read without a connection and for a tag or a commit, which never moves;
   - the project, environment and app names.

   The port comes from the Dockerfile's `EXPOSE`, the framework, a `PORT` in the sample variables file, or the language. An app whose Dockerfile exposes no port, with nothing else naming one, runs as a worker, with no address, and the detection warns so (`detect.no_port`). An `EXPOSE` inherited from the base image is not read (a web server's image, say): give the port the app listens on to reach it.

   An image has no branch, directory, build or push: it runs as it is. A summary beside the settings lists what the flow will make, and the detection's blockers. On a phone each part folds away behind a button beside its title. **Review plan** stays off while a required variable is empty, and while a choice is not finished: a variable set to "Type a value" with nothing typed, "My own domain" without its host name, or an existing database without its id. **Back** to the repository starts the next repository from its own detection: nothing chosen for the last one is kept.

   **My own domain** takes a domain your workspace has verified (**Domains**: add it, set the record it shows, check it). Until it is verified, or while it already answers another route, the plan warns (`domain.unverified`, `domain.bound_elsewhere`) and the flow deploys without the domain. Once the flow binds the domain itself, these warnings become blockers.
3. **Review.** The plan says what the flow will do, what it will not do (it never copies data, changes DNS records or deletes anything that existed before it), and its blockers, warnings and notes. A finding's **Change it** opens the setting it is about.
   - **Deploy** stays off while a blocker stands.
   - When the plan deploys nothing (no builder is installed here, say), it says so before you confirm, and the button reads **Create, deploy nothing**.
   - **Deploy** creates the flow and opens its page.

   A plan that changes the branch, the directory, the port or the target reads the repository again. The settings then show that reading: picking one app of a monorepo brings its variables, commands, port and database, and a target chosen says what it lacks for this deploy (no public address, say). When that reading changes your choices (it names a variable the last one did not, or no longer names one), the review reads the plan once more with them, so the plan you review is the one **Deploy** sends.

**The values you type.** A value typed for a variable stays in the page's memory only: never in its address, the browser's storage, a log or an error. It leaves the page only with the create, and only for a variable the current reading names: a value typed for a variable of another directory stays typed and is not sent. It is dropped once the flow is created, when your session ends (while the plan is read or at the create), when you go back to the repository, and when you leave the page. A create refused for another reason keeps it, so you fix what the review says and deploy again without typing it again. When a variable set to **Type a value** has nothing typed (your session ended, or the directory you picked brings it), the review names it, **Change it** opens the variables, and **Deploy** waits until it is typed.

**When the create is refused, nothing was created, and the review says why:**
- the plan changed, or a blocker now stands: the review reads the plan again;
- your session ended: the values you typed were dropped;
- a permission is missing: it is named;
- the Git host did not answer when the plan was checked again, or too much was read this minute: deploy again a little later.

**When the create is not answered.** The flow may have been created. The review links to it, and **Send again** sends the same attempt, which makes one flow at most. Each attempt has its own idempotency key.

**Copy as CLI** copies the same request as a `ever-one deploy` command (see below). It never copies a value. A value you typed becomes `--var NAME=-`, read from standard input. What the command line cannot say (a second typed value, a value from the database, the app's own default, build and start commands) is written under the command.

### Following a flow

Every flow has a page of its own, `/deploy/flows/<flow>`, whether it was started in the console, from the command line, the API or MCP. It shows each step as it changes (waiting, running, done, reused, skipped, failed, taken back), within a couple of seconds of the change, and reads the flow once more whenever the live connection opens, so a flow that ended just before is seen to end. When the live connection is down it reads a running flow again every 5 seconds until the flow ends, or until reading it is refused. Following a flow takes the permission `deploy-flow:read` (the action `deploy-flow.get`); without it the page says which permission is missing.

When the flow ends, the page says how:

| Ending | What the page shows |
|--------|---------------------|
| Deployed | The address (opened in a new tab), the commit, and a link to the project. When there is no address yet, it says why. |
| Created, nothing deployed | What the flow made, and why nothing runs (for example, no builder is installed here). It never says the app was deployed. |
| The deploy failed | The diagnosis: the failed step, the cause, the fix, and the next thing to do. What the flow made stays. |
| Failed | The step that failed and why, when the flow failed without a diagnosis (its deploy ran out of attempts or time, say). Nothing was taken back: what the flow made stays. |
| Failed, and what it made was taken back | It failed before its deploy began, and all it made was taken back: the list of what was taken back (anything that existed before the flow is never removed). |
| Failed, and part of what it made was taken back | It failed before its deploy began: what was taken back, and what was kept, each with why (a removal that failed, a protected object, something still in use). When nothing could be taken back, the title is just "Failed" and the page lists what was kept. |
| Failed, and its clean-up did not finish | The flow's program ended without finishing the flow: its clean-up failed, it ran past its 2-hour limit, or the program is gone. A daily job ends such a flow once it has been left running for 3 hours, and the page shows the cause. Some of what it made may remain. |
| Canceled | Before its deploy began, what was taken back and what was kept; after it began, that nothing was taken back. |
| Not created | The flow was detected or planned and never confirmed: nothing was created. Each run of `ever-one deploy` records its own detection and plan, so a run with the same `--key`, which follows the earlier flow, also leaves one of these. Such flows go after 7 days. |

A flow's deploy has begun once its deploy step has run, made its deployment or been asked for. From then on a failure or a cancel takes nothing back.

Only the person who started a flow can retry it; a retry is a new run that skips what was already done. Whatever the answer, the page reads the flow again and says where it is now: a flow that is not failed any more (retried elsewhere, say) is shown as it is. If the retry is not answered, the page says whether the flow still reads failed rather than retrying on its own.

### Retry with values

A value you typed when the flow was created is not kept for a retry. When a variable that takes a typed value had not been set yet, the retry is refused with `a value is needed for: NAME`, and the page names the variable. The page does not take values: retry through the API, with the values in the request's body (never in its address or a command line):

```bash
curl -X POST "$ONE_URL/v1/deploy-flow/flows" \
  -H "Authorization: Bearer $ONE_API_KEY" -H "Content-Type: application/json" \
  -H "Idempotency-Key: $(uuidgen)" --data @retry.json   # {"flow":"dfl_…","values":{"NAME":"…"}}
```

Delete `retry.json` once the retry is answered.

### When a deploy fails

The diagnosis card names the step that failed, what caused it and how to fix it, with one button for the next thing to do:

| Next | Where it goes |
|------|---------------|
| Set the variable | The project's variables |
| Change the port, or give it more memory | The app's processes |
| Retry | A new run of the flow (its creator only) |
| Who to ask | This section: the fix is not one you can make from the console, so ask whoever runs this installation, with the flow's id |
| Read what to do | This section, when the diagnosis names a fix whose object the page does not know (the project or the app was not made) |

A fix made elsewhere (a variable set, a port changed) is picked up by the retry, which runs the failed step again and skips what was done.

## `ever-one deploy <repository>`

```bash
export ONE_URL=https://one.example.com ONE_API_KEY=…
ever-one deploy https://git.example.com/acme/shop --plan        # what it would make, nothing created
ever-one deploy https://git.example.com/acme/shop --yes         # create it and follow it to its end
```

The command detects the repository, prints the detection and the plan (every operation, what is skipped and why, the findings), asks before it creates (on a terminal; elsewhere it needs `--yes`), then prints the flow's id and follows it, printing each step as it changes. It calls the same routes as the API below, so a flow made here is the same as one made through REST or MCP.

| Flag | What it does |
|------|--------------|
| `--ref`, `--root`, `--port`, `--target`, `--builder` | the branch, tag or commit; the directory in a repository with several apps; the port the app listens on; the target to place what the flow makes on; how it is built in place of what was detected (`dockerfile`, `detect` or `static`) |
| `--project`, `--env`, `--name` | an existing project or the name of a new one; the environment (default `production`); the app's name |
| `--var NAME=value`, `--var NAME=-` | a variable's value; `NAME=-` reads it from piped standard input (at most 64 KiB, not read with `--plan`). Give a secret as `NAME=-`: an argument shows in the process list and the shell's history |
| `--generate NAME` | a value the platform generates once |
| `--database`, `--domain`, `--no-push` | `create`, `none` or an existing database; `generated` or your own host name, which must be a domain your workspace has verified (the plan warns until it is); do not deploy on every push |
| `--plan` | print the detection and the plan, create nothing |
| `--yes` | create without asking |
| `--allow-no-deploy` | with `--yes`, create a flow whose plan deploys nothing |
| `--key` | the create's idempotency key (default: a new one each run) |
| `--no-wait` | stop once the flow is created |
| `--json` | one JSON document at the end: `detection`, `plan`, `flow`, `deploys`, `deployed` |

Values and the key are never printed, logged or put in an error. The platform's address and key come from `ONE_URL` and `ONE_API_KEY` only.

### Exit codes

Exit 1 always means this run created nothing, so a script may run it again (with a new `--key` if it gave one). Exit 2 means a flow exists, or may, and did not end deployed, or could not be followed to its end; a command line or environment the command refuses exits 2 as well, as every `ever-one` command does. `ever-one deploy --help` lists the same endings.

| Code | Ending |
|------|--------|
| 0 | The flow deployed what its plan says: its address is printed, or why there is none yet. |
| 0 | A flow whose plan deploys nothing (confirmed on a terminal, or with `--allow-no-deploy`) made its other objects: `created    nothing deployed: <reason>`, and `--json` says `"deployed": false`. |
| 0 | `--plan` printed a plan that is not blocked; nothing was created. |
| 0 | `--no-wait`: the flow was created (or the `--key`'s flow for this same request was named) and is not followed. |
| 1 | A blocker stands (`--plan` too); the findings are printed. |
| 1 | Nobody confirmed: no `--yes` and no terminal to ask on, or the answer was no. |
| 1 | Under `--yes`, a plan that deploys nothing, without `--allow-no-deploy`. |
| 1 | The plan changed since it was shown: run the command again to see the new one. |
| 1 | The `--key` was used for another request: the flow it made is named, never followed; use another `--key`. |
| 1 | The platform refused the detection, the plan or the create, or failed before the create. |
| 2 | The flow failed or was canceled (the failed step and the diagnosis are printed), or the `--key` already made this same request's flow and it ended so: use another `--key` to try again. |
| 2 | Following stopped short of the end (refused, the platform not answering, or the time limit): the flow may still be running, and how to read and cancel it is printed. |
| 2 | A create attempt was not answered (no answer, or a 5xx) and no later attempt was accepted or named the `--key`'s flow: the flow may have been created, and how to read it is printed. |
| 2 | The command line or the environment was refused (a flag, a `--var` that is not `NAME=value`, `ONE_URL` or `ONE_API_KEY` not set). |

**Exit 0 is not always a deploy.** A plan skips its deploy when the installation cannot deploy what it found (no builder for a repository: `builder_unavailable`). The plan then says `deploys    nothing: <reason>`. Under `--yes` nobody reads the plan, so such a plan is refused (exit 1) before anything is made, unless you add `--allow-no-deploy`. When a person confirms it, or with `--allow-no-deploy`, the flow makes the other objects and ends with `created    nothing deployed: <reason>`, exit 0, and `--json` says `"deployed": false`. A flow that deployed but has no address yet says `deployed   no address yet: <reason>`.

**Running it again with the same `--key`.** A key is yours alone and answers one flow. A later run with the same key creates nothing else. When the run asks for the same thing as the run that made the flow (the same repository, read through the same connection, the same ref, root, port, connection, target, builder and choices, variables by name), it says `this --key already made your flow dfl_… (…) for this same request`, and follows that flow (exit codes as above), or with `--no-wait` says how to read it; when that flow already ended failed or canceled, it says so and exits 2: use another `--key` to try again. When the run asks for something else (another repository, project or name, say), it follows nothing: it says `this --key was used for another request: it answers your flow dfl_… (…); nothing was created: use another --key`, and exits 1. The platform decides which (the create's `409 idempotency_mismatch` says `same_request`), from what it stored for each flow, never from the command's own reading of the repository's address. The connection the repository is read through counts, so after the workspace's Git connections change (one added, one removed, or one made again when its token is replaced), the same command run again with the same `--key` may read through another connection: it is then another request, refused with exit 1, and another `--key` deploys it.

**What a run with the same `--key` does not change.** A branch is compared by its name, never by the commit it points at, and a variable by its name, never by its value. So when the branch moved since the earlier flow ran, when you give a variable another value, or when a default in the repository's sample file changed with the branch, the run is still the same request: it follows the earlier flow, which is what ran, and changes nothing. The command then says so after the ending (`this run changed nothing: the branch moved since your flow dfl_… ran commit …, and this run detected …`, `this run changed nothing: the values given for NAME were not set`), and `--json` has `not_applied`: the two commits, and the variables by name, never a value. Use another `--key` to deploy the new commit or set the new values. The same is said when the command stops following that flow before it ends (from the last view it read), and when that flow had already ended failed or canceled (the values only: that flow is not read then).

**When it stops following.** The flow runs on the platform, not in the command. If the command stops following before the flow ends (the platform stops answering, or the time limit), it says the flow may still be running, how to read it (`ever-one call deploy-flow.get '{"flow":"dfl_…"}'`) and how to cancel it (`ever-one programs cancel prg_…`, the `program` in the flow's view). The flow's id is printed as soon as the create answers (with `--json`, on standard error), so a run you interrupt (Ctrl-C) has named it already.

## In the API

| Step | REST |
|------|------|
| detect | `POST /v1/deploy-flow/detect` `{ "repository", "ref"?, "root"?, "port"?, "target"?, "builder"? }`: `builders` in the answer lists how it may be built; a `builder` the directory cannot be built by is a blocker (`detect.builder_unavailable`) |
| search | `GET /v1/deploy-flow/search` (`query`, `host`?, `page`?): public repositories by name; `GET /v1/deploy-flow/search/hosts`: the Git hosts here that search, in the order a search without `host` tries them |
| targets | `GET /v1/deploy-flow/flows/{flow}/targets`: each target the team can use (its own, and those offered to it), with what it lacks for this flow's deploy (`lacks`: `public_ingress` when the deploy has a route, `build` when it is built and neither the target nor a builder of the workspace's own or Ever-managed builds it, `volumes` for a stack; `notes`: the build, done on the workspace's builders, or not known while a builder does not answer), before one is chosen; it needs `compute:read` |
| plan | `POST /v1/deploy-flow/plans` `{ "flow", "project"?, "environment"?, "name"?, "database"?, "domain"?, "push"?, "variables"? }` |
| create | `POST /v1/deploy-flow/flows`: the plan's input with the `plan_hash` you read and `values`? (by name), and an `Idempotency-Key` header |
| retry | `POST /v1/deploy-flow/flows` `{ "flow", "values"? }` on a failed flow, its creator only: the values a variable not set yet still needs, and an `Idempotency-Key` header |
| follow | `GET /v1/deploy-flow/flows/{flow}` |
| list | `GET /v1/deploy-flow/flows` (`status`?, `limit`?, `cursor`?); with `idempotency_key`, only the flow your own key made, while the key is kept (none for another account's key; no `cursor`): a caller that lost a create's answer learns its flow without creating |

A create answers `202` with the flow. It is refused with `409 plan_changed` (with the new plan) when the plan changed since you read it, `422 plan_blocked` (with the findings) when a blocker stands, and `409 idempotency_mismatch` when your key already made a flow for another request: that answer names your flow (`flow`, `flow_status`, `poll`), never another caller's, and says whether that flow answers this same request (`same_request`: the same repository as stored, read through the same connection, the same ref, root, port, connection, target and choices, variables by name; the flow's id and the plan's hash do not count, since a second run detects a new flow and a branch that moved changes the plan, not the request). A repository is stored as `host:owner/name`, which names the provider, not its instance: two self-managed instances of one provider are two connections of the workspace, so the connection the detection read through counts, and a repository read anonymously is read on the provider's own instance. A create that names no flow, or that gives detect fields beside its flow (it detects again), has not read the repository yet: unless it names its connection, it is never the same request.
