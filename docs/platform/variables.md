---
title: "Variables"
description: "Configuration and secrets for hosted resources: scopes, references to other resources, predefined values, and what a release pins."
sidebar_position: 12
---

A **variable** is one name a hosted [resource](/platform/resources) receives in its environment: a plain value, a secret, or a reference to other values. Variables live at four **scopes**:

| Scope | Holds | Reaches a resource |
|---|---|---|
| **Workspace** | values every project shares | only when referenced (`${{ workspace.NAME }}`) or marked **inherit** |
| **Project** | values a project's resources share | only when referenced (`${{ project.NAME }}`) or marked **inherit** |
| **Environment** | one environment's values (`env_…`) | always, for every resource of that environment |
| **Resource** | one resource's own values (`res_…`) | always |

A workspace or project variable can be **narrowed to an environment name** (every `production`): a resource in another environment never reads it, directly, through a reference or by inheritance. When one name is set at several places, the most specific wins: resource, then environment, then project (narrowed), project, workspace (narrowed), workspace.

Ever Zero projects keep their [secrets](/platform/secrets) exactly as before. A hosted resource inside a project can read them by reference (`${{ project.NAME }}` reads the project's secret of that name in the resource's environment, `${{ workspace.NAME }}` the team's).

## Kinds and flags

- **plain**: a value anyone with `secrets:read` can read. Plain values are sealed at rest; one that looks like a secret (a credential prefix, a URL with a password, a long random string, a secret-looking name) is flagged so you can make it a secret.
- **secret**: write-only. Its value is never shown again, by any surface; it is kept in the project's secrets backend (`ever` by default) at the variable's own address. Naming another backend for one secret needs `secrets:manage`. A secret under 8 bytes is accepted with a warning: logs cannot hide it.
- **reference**: a value with `${{ … }}` in it (set any value containing `${{` and it becomes one).
- **generated**: a secret the platform makes once, from a generator (see [Generated values](#generated-values)).
- **file**: content mounted into the process at a path instead of being injected (see [Files](#files)).
- **external**: a key that lives in a secret manager you run, read only at deploy (see [External secret managers](#external-secret-managers)).

Flags: **phase** (`runtime`, the default; `build`; `both`), **inherit** (shared variables), **literal** (keep `${{ }}` as text), **required** (a release is refused while it has no value, also when another value reads it), **multiline**, a **description** and a **position** for the console's order.

Setting a variable that exists **without a value** changes its flags only: the value and the kind stay (so a secret's description or phase can change without sending the secret again). Changing the kind needs the value. A set that meets another change to the same variable is refused with 409 `changed-meanwhile`.

Names are `[A-Za-z_][A-Za-z0-9_]*`, up to 128 characters (lower case is allowed), never under `ONE_`, `EVER_ONE_` or `EVER_AUTH_`. A value is at most 64 KiB, a scope holds at most 500 variables, and one process receives at most 1,000 variables and 1 MiB. No single value may expand past 1 MiB through its references either (`configuration-too-large` names it). A secret counts 1 KiB toward these sizes: its real size is not read when a configuration is resolved.

## References

| Written | Means |
|---|---|
| `${{ project.SENTRY_DSN }}`, `${{ workspace.NAME }}` | a shared variable |
| `${{ environment.NAME }}`, `${{ self.NAME }}` | a variable of the resource's environment, or of the resource itself |
| `${{ api.internal_url }}` | an output of resource `api` in the same environment |
| `${{ project:acme-shop/api.internal_url }}` | an output of a resource of another project, in the environment of the same name |
| `${{ ext:acme-bao/shop/prod#stripe_key }}` | key `stripe_key` at path `shop/prod` of the secret manager bound as `acme-bao` |

Values may mix text and references: `postgres://${{ self.DB_USER }}:${{ self.DB_PASSWORD }}@db:5432/app`. A value with any secret part is a secret. A reference to a name that does not exist fails the resolution (it never becomes empty), and so does a cycle (`A` → `B` → `A`, printed) or a chain deeper than 8.

**Outputs.** An `app` resource offers `internal_host` (`<resource>.<environment>.internal`), `internal_url`, `port` (its first process's first port), and `host` and `url` (its first route's first host). A database declares `url`, `host`, `port`, `user` and `password`; its values arrive with managed databases.

**Across projects** only non-secret outputs resolve, always in the environment of the same name (`development` reads `development`), and only for someone who may read the other project's resources; anyone else is told the project does not exist.

## Generated values

Set a variable with a `generator` instead of a value and the platform makes the value **once**, from the operating system's random source, and keeps it as a secret. It is never shown, and nothing makes it again implicitly: releases, redeploys and changes to the variable's flags all keep it.

| Generator | Makes |
|---|---|
| `{"type": "password", "length": 32, "charset": "alnum"}` | a password of 8 to 128 characters; `charset` is `alnum`, `ascii_printable` or `hex` |
| `{"type": "hex", "bytes": 32}`, `{"type": "base64", "bytes": 32, "url_safe": false}` | 8 to 512 random bytes, encoded |
| `{"type": "uuid"}`, `{"type": "ulid"}` | an identifier |
| `{"type": "keypair", "algorithm": "ed25519"}` | a private key (PKCS#8 PEM); the public key is a plain sibling variable `NAME_PUBLIC`. Algorithms: `ed25519`, `p256` (both with the public key as hex), `rsa-2048`, `rsa-4096` (public key as PEM) |
| `{"type": "htpasswd", "user": "admin"}` | a `user:hash` line (bcrypt) for HTTP basic authentication; the password is a secret sibling `NAME_PASSWORD` |
| `{"type": "username", "prefix": "app_", "length": 12, "lowercase": false}` | a user name starting with a letter; `lowercase: true` for services that refuse capitals |
| `{"type": "jwt", "secret": "JWT_SECRET", "claims": {"role": "anon"}}` | a token signed (HS256) with the current value of another secret or generated variable of the same place; `iat` is added when absent |

**Rotate** a generated variable to make a new value: `POST /v1/secrets/variables/{id}:rotate` with `{"confirm": "<the variable's name>"}` (the name typed is the confirmation). Its sibling is made anew with it. A rotated value is a configuration change like any other: deploy to apply it. A token is signed again only when the token itself is rotated. Unsetting a generated variable leaves its sibling in place: unset that too if you no longer need it.

## Files

A **file** variable's value is the content of a file mounted into every process of the resource:

```json
{ "resource": "res_…", "name": "NGINX_CONF", "value": "server { … }",
  "file": { "mount_path": "/etc/nginx/conf.d/app.conf", "mode": "0444" } }
```

- `mount_path` is an absolute, normalised path, never under `/proc`, `/sys` or `/dev`. `mode` is octal text or a number (`0444` by default), `uid` and `gid` set the owner.
- `"secret": true` keeps the content as a secret: it is never shown again, at most 64 KiB, and mounted from memory (tmpfs) rather than from the node's disk. Plain content is at most 1 MiB; one resource's files hold at most 16 MiB.
- `"render": true` expands `${{ … }}` inside a plain file's content when a release is made. A rendered file that reads a secret is itself delivered as a secret file.
- Setting a file again without a `value` keeps its content (to move it or change its mode). Two files at one path refuse the configuration, naming both; a file cannot be read as a value by a reference.

A listing shows each file's mount; `GET /variables/{id}` returns a plain file's content. The resolved view (`GET /resources/{id}/config`) lists `files` with their paths, modes and, for plain ones, sizes.

## External secret managers

A workspace can **bind** a secret manager it runs and let its resources read keys from it. The key's value is never copied into Ever One: a variable names the key, a release pins its version, and the value is read from the manager where it is delivered.

```json
POST /v1/secrets/bindings
{ "label": "acme-bao", "backend": "openbao",
  "config": { "addr": "https://bao.example.com:8200", "mount": "kv" },
  "credential": "<a token that may read>",
  "assignments": [{ "project": "acme-shop", "environments": ["env_…"] }] }
```

- **label**: letters, digits, `-` and `_` (not starting with `sbd_`, which is how a binding's id starts). It is what a reference writes: `${{ ext:<label>/<path>#<key> }}`. A variable of kind `external` with `"external": {"binding", "path", "key"}` is the same thing under a name.
- **credential**: sealed at rest and never shown again; a later bind with the same label and no credential keeps it. Unbinding removes it.
- **assignments**: the projects, and optionally the environments of each, whose resources may read through the binding (none listed: every environment of the project). A resource anywhere else is refused, naming the binding. Posting again with the same label changes the settings, the credential or the assignments.
- Binding and unbinding need `secrets:manage`. Anyone with `secrets:read` lists bindings (`GET /v1/secrets/bindings`, which also lists the managers this installation can bind) and the **names** of the keys at a path (`GET /v1/secrets/bindings/{label}/keys?path=…`); nobody is shown a value.

| Manager | Settings | A reference reads |
|---|---|---|
| `openbao` (OpenBao or Vault, KV v2) | `addr` (an `https` address), `mount` (`secret` by default), `namespace` (optional); the credential is a token | field `<key>` of the entry at `<mount>/data/<path>`; versions are KV v2's, so a rollback reads the version its release pinned |
| `doppler` | `project`; the credential is a token that may read it | secret `<key>` of config `<path>` (`ext:billing/prd#STRIPE_KEY`). Doppler gives no earlier value back: a release whose pinned value has since changed gets the current one, and is told |
| `aws` (AWS Secrets Manager, or Parameter Store with `"service": "ssm"`) | `region`, `service` (`secretsmanager` by default); the credential is an access key as JSON: `{"access_key_id": "…", "secret_access_key": "…"}` (and `"session_token"` for a temporary one) | secret `<path>` (`ext:fleet-aws/prod/stripe#api_key`), or parameter `/<path>`; versions are the secret's version ids, or the parameter's numbers |
| `gcp` (Google Cloud Secret Manager) | `project`; the credential is a service account's key file (JSON) | secret `<path>`; versions are Secret Manager's numbers |
| `azure` (Azure Key Vault) | `vault`, `tenant`, `client_id`; the credential is the application's client secret | secret `<path>`; versions are Key Vault's version ids |
| `infisical` | `project`, and `addr` for an Infisical you run (the hosted one by default); the credential is an access token, or a machine identity as JSON: `{"client_id": "…", "client_secret": "…"}` | secret `<key>` of environment `<path>`, in a folder when the path names one (`ext:vault/prod/billing#WEBHOOK_SECRET`); versions are Infisical's numbers |

For `aws`, `gcp` and `azure`, where one secret is one text, `<key>` is a field of the secret's JSON (`{"api_key": "…"}` read as `#api_key`), or `value` for the whole text. Only text secrets can be referenced.

A binding's address is checked like any address a customer supplies: `https` only, and never a private, loopback or link-local address, unless the operator of a self-hosted installation allows private addresses for that manager (`"allow_private": true` in the settings of the `secrets-openbao` or the `secrets-infisical` plugin). A link-local or cloud metadata address stays refused even then, whether the address is written in the binding or a name resolves to it. `aws`, `gcp`, `azure` and `doppler` bindings name no address: their calls go only to those services' own hosts.

A key's version is asked from the manager the first time a variable that reads it is resolved, and then every 15 minutes. A new version marks the resources that read the key as [changed](#configuration-changed), like any other change.

## Predefined values

Every runtime process also receives `EVER_ONE_PROJECT`, `EVER_ONE_ENVIRONMENT`, `EVER_ONE_RESOURCE`, `EVER_ONE_PROCESS`, `EVER_ONE_RELEASE`, `EVER_ONE_DEPLOYMENT`, `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF` (when the release has them), `EVER_ONE_INTERNAL_HOST`, `EVER_ONE_HOST` and `EVER_ONE_URL` (when it has a route), on previews `EVER_ONE_PREVIEW_REF` and `EVER_ONE_PULL_REQUEST`, and `PORT` (its first port) unless you set `PORT` yourself. A build receives `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF` and `EVER_ONE_BUILD`. Turn them off per resource with the `predefined` setting. On a server, an app calls a process of its own with `reach: app` at `<process>.$EVER_ONE_INTERNAL_HOST`: the bare name may be another app's process in the same environment.

## What a release holds

A release made from a resource's spec holds names, plain values, plain files and **references** to secrets and secret files (their backend, address and version), never a secret value; the value is fetched just in time when the process starts. The release also records the configuration's hash (predefined values are not part of it).

## Versions and rollbacks

Every write of a secret kept in the `ever` backend is a new **version** of that value (the variable shows it as `value_version`). A release pins the version its variable had when the release was made, so the release keeps reading that value after the secret changes, and going back to an older release brings its secrets back with it.

The backend keeps the newest 10 versions of each value, each for 30 days after it was replaced; the current version is always kept. An unset variable keeps its value for 30 days too, so releases that pin it keep working; then the value and the variable's record are removed. A release whose pinned version is gone reads the **current** value instead, and whoever delivers it is told which pins had expired. Backends without versions (and Zero's project and team secrets, which are read by name) always give the current value.

## Configuration changed

When a variable, a resource's settings or a Zero secret changes, the platform works out again what each affected resource would receive and compares it with what its running release holds. A resource whose configuration differs gets the condition `ConfigChanged`, with the names that differ:

- the resolved view (`GET /v1/secrets/resources/{id}/config`) carries it as `drift` (`type`, `names`, `since`);
- `config.drifted` is published once on the workspace's `secrets` topic with `resource_id`, `names` and the resource's `config_change` policy (`notify` unless set; `redeploy` by default in a preview environment).

The condition clears when a release with the current configuration becomes the running one, or when the value is put back. Changes no event announces (another resource's output, for example) are found by a check that runs every 5 minutes. Only resources that run a release are compared.

The policy is recorded and announced; nothing redeploys or restarts a resource on its own yet.

## Import and export a `.env`

**Import** reads a `.env` text into the variables of one place (a resource, an environment, a project's or the workspace's shared variables):

```bash
ever-one vars import .env --resource res_…            # a dry run: what each line would do
ever-one vars import .env --resource res_… --apply    # make the changes
```

- The text is the usual `.env`: `KEY=value` lines, an optional `export ` in front, `#` comments, single quotes (kept as they are, across lines), double quotes (`\n`, `\t`, `\"`, `\\`, `\$`; across lines). `${VAR}` and `$VAR` are kept as text unless you ask for `expand`, which replaces them with earlier entries of the same text and nothing else. `${{ … }}` is a [reference](#references), as everywhere.
- Without `apply` nothing changes. The answer lists every entry with what it would do: `create`, `update`, `unchanged`, `conflict` or `skip`, and the lines that could not be read, by number. It never repeats a value, nor any text of a line it could not read.
- A key pasted without quotes over several lines is one line that could not be read, at its first line, through the line that ends it (one whose last `-----END ` comes after its last `-----BEGIN `, so an END line that opens the next certificate of a chain does not), or to the end of the text when no line ends it (the answer says which): its `-----BEGIN …-----` line as a value, on the line after `NAME=`, or on lines of its own, with key data after it on that line or not. None of its lines is read as an entry. Put a key in double quotes as a variable's value.
- A key on one line after `NAME=`, its line ends written `\n`, is an ordinary value, kept as written, when its last `-----END …-----` comes after its last `-----BEGIN …-----` and it ends in `-----` (a last line end written out allowed: `\n`, or a run such as `\r\n` or `\n\n`); otherwise its line opens a block, as above. On a line of its own, without `NAME=`, it is a line that could not be read.
- A new name that looks like a secret (`*_KEY`, `*_SECRET`, `*_TOKEN`, `*PASSWORD*`, `*_DSN`, `DATABASE_URL`, or a value that looks like one) becomes a **secret**. `secret` and `plain` (lists of names) decide it for you; `skip` leaves names out.
- An existing plain value is updated, or reported `unchanged`. An existing secret is always set again: a secret is write-only, so the platform does not say whether the value differs.
- A **conflict** is an entry the import will not decide for you: a name that is a generated value, a file or a key of a secret manager here, or a plain value for a name that is a secret of the project or the workspace (it would take the secret's place). With `apply`, an import that still has a conflict or an unreadable line is refused whole (`409`); answer each with `secret`, `plain` or `skip`, or fix the text.
- At most 500 entries. Each entry that is applied is set like any other variable: audited one by one, and resources that use it show a [configuration change](#configuration-changed).

**Export** writes what a resource receives ([resolved](#do-it-from-the-api-the-cli-or-an-assistant), references expanded) as `.env` text or JSON: names, sources and plain values.

```bash
ever-one vars export res_… > web.env
ever-one vars export res_… --format json
```

Secret values are not part of it: a secret is written as a comment line (`# STRIPE_KEY is a secret (not exported)`). The secret values leave by one door only: `POST /v1/secrets/resources/{id}/variables:export` with `{"secrets": true}`, from a signed-in browser session (the console) of someone with `secrets:manage`. An API key, the CLI, a tool or the assistant is refused. Every such export is written to the audit log as `secrets.exported` (who, which resource, how many values; never a value).

## In the console

- **Project → Variables** shows one place at a time: what the project shares, an environment's values, or one resource's own. Pick the environment and the resource at the top; the choice is in the address, so the view can be shared.
- **Add variable** sets one: a plain value (it may hold references), a secret (write-only), or a generated value. While you type `${{` in a value, the console offers what a reference can name here: this resource's, the environment's, the project's and the workspace's variables, the other resources' outputs, and the labels of the bound secret managers. Arrow keys move through the list, Enter or Tab takes one, Escape closes it.
- **Edit as .env** shows the place's variables as `.env` text, with a secret as `NAME=<set>`: leave that line and the secret stays as it is. **Preview changes** runs the [import](#import-and-export-a-env) as a dry run and lists what would change; a conflict is answered there (make it a secret, or leave it out) before **Save** applies it. Removing a line removes nothing: remove a variable from the table.
- For a resource, **What it receives** lists every name its processes get and where each comes from, shows **Configuration changed** while that differs from the running release, and downloads the `.env` (with the secret values for someone with `secrets:manage`, which is audited).
- **Shared variables** (workspace) holds the values every project can use; **Secret managers** binds the [secret managers](#external-secret-managers) you run, assigns them to projects, and lists the key names at a path with the reference that reads each.

## Do it from the API, the CLI or an assistant

| Action | REST (under `/v1/secrets`) | CLI |
|---|---|---|
| `variables.list` | `GET /variables?workspace=true\|project=…\|environment=…\|resource=…[&environment_name=…]` | `ever-one vars list --project shop` |
| `variables.set` | `POST /variables?…` or `POST /resources/{id}/variables` | `ever-one vars set --resource res_… NAME value` (`--secret --stdin` keeps a secret out of the shell history; `--generate password` makes it; `--mount /etc/app.conf --stdin < app.conf` mounts a file) |
| `variables.get`, `variables.unset` | `GET`, `DELETE /variables/{id}` | `ever-one vars unset var_…` |
| `variables.rotate` | `POST /variables/{id}:rotate` | `ever-one vars rotate var_… --confirm NAME` |
| `variables.resolve` | `GET /resources/{id}/config[?phase=build]` | `ever-one vars resolve res_… [--build]` |
| `variables.settings` | `PUT /resources/{id}/settings` | `ever-one vars settings res_… --predefined false` |
| `variables.import` | `POST /resources/{id}/variables:import`, or `POST /variables:import?project=shop` | `ever-one vars import .env --resource res_… [--apply] [--secret NAME] [--plain NAME] [--skip NAME]` |
| `variables.export` | `GET /resources/{id}/variables:export?format=env` | `ever-one vars export res_… [--format json] [--build]` |
| `secrets.bindings` | `GET /bindings` | `ever-one secrets bindings` |
| `secrets.bind` | `POST /bindings` | `ever-one secrets bind acme-bao --backend openbao --config '{"addr":"https://…","mount":"kv"}' --credential-stdin --assign acme-shop=env_…` |
| `secrets.unbind` | `DELETE /bindings/{label}` | `ever-one secrets unbind acme-bao` |
| `secrets.keys` | `GET /bindings/{label}/keys?path=…` | `ever-one secrets keys acme-bao shop/prod` |

The same actions are MCP tools and assistant tools. Reading needs `secrets:read`, changing `secrets:write`. Every change, a resource's settings included, is audited (names and places, never values) and published as `variables.changed` on the workspace's `secrets` topic.

A secret set through an assistant is part of that conversation, like anything else typed into it: set secrets from the console, the CLI (`--secret --stdin`) or the API when the conversation should not hold them. The same holds for a binding's credential (`ever-one secrets bind … --credential-stdin`).
