---
title: "Access control"
description: "Who may do what, where: team roles, role bindings on projects, environments and resources, groups, service accounts and deploy tokens, keyless CI, support access, second factors, and asking why."
sidebar_position: 2
---

Every member of a team holds a **team role**. On top of it, a **role binding** gives someone more rights on one project, environment, resource or server, and nowhere else. That is how a contractor deploys to staging but not to production, or a CI job deploys one project and reads nothing of the others.

Everything on this page is the same action through the console, the REST API, the `ever-one` CLI and MCP. Each change is recorded in the [audit log](/platform/audit).

## Team roles

| Role | Holds |
|---|---|
| **Guest** | Only `teams:read`: they see the team, and anything else comes from their bindings. |
| **Viewer** | Reads the team's projects and resources. |
| **Member** | Works in projects: reads, creates, writes, attaches and uses. |
| **Admin** | Everything but deleting or transferring the team. Admins also read the audit log and the access settings. |
| **Owner** | Everything. |

A team can also define **custom roles**, a named list of permissions. A permission is written `<plugin>:<verb>`, such as `deployments:create` or `logs:read`.

## Role bindings

A binding says **who** gets **what**, **where**, and optionally **while** a condition holds or **until** a date:

- **Who:** a member, a [service account](#service-accounts-and-deploy-tokens) or a [group](#groups).
- **What:** a preset, a level or one of the team's custom roles.
- **Where:** the workspace, one project, one environment, one resource, or one compute target (a server, pool or cluster).

Bindings only add rights: there are no deny rules. The rights someone has on an object are their team role's permissions, plus those of every binding of theirs, or of a group they are in, whose scope contains the object. A binding on a project covers its environments and resources.

### Levels

Each level includes the ones above it:

| Level | Grants |
|---|---|
| `view` | Reads, except sensitive ones |
| `view-sensitive` | Sensitive reads too: logs, the audit log, consoles |
| `deploy` | Deploys, rollbacks, restarts, promotes and job runs; approving where a rule names them |
| `write` | Creating, writing, attaching, using and opening a shell |
| `delete` | Deleting |
| `admin` | Managing bindings, rules and tokens **inside the scope** (never team roles) |

### Presets

| Preset | Grants |
|---|---|
| `viewer` | `view` |
| `developer` | `write` in unprotected environments, `view-sensitive` in protected ones such as production |
| `deployer` | `deploy` in every environment in scope (approvals still apply), and `view-sensitive` |
| `operator` | `write` everywhere in scope |
| `admin` | `admin` in scope |
| `app-operator` | `write` without opening a shell |
| `app-user` | `view`, and using the app |

A binding never grants team-level permissions such as managing members, billing or single sign-on: those stay with team roles.

### Conditions and labels

Projects, environments and resources carry **labels** (`team=payments`, `tier=critical`). A condition narrows a binding to the objects that match:

```json
{ "all": [ { "attr": "labels.team", "op": "in", "values": ["payments"] },
           { "attr": "env.protected", "op": "in", "values": ["false"] } ] }
```

`attr` is `labels.<key>`, `project.labels.<key>`, `kind`, `env.kind`, `env.name` or `env.protected`. `op` is `in`, `not_in` or `exists`. A condition has at most 8 clauses. A clause about something the object does not have never matches.

### Making a binding

You can grant only what you hold there yourself. Reading bindings takes `access:read`, and changing them takes `access:manage` (admins and owners have both).

```bash
ever-one access bind --account <account-id> --preset developer --project <project-id>
ever-one access bind --group grp_… --preset deployer --environment <environment-id> --expires-at 2026-12-31T00:00:00Z
ever-one access bindings
ever-one access unbind rb_…
```

`POST /v1/teams/{team}/bindings` takes the same fields:

```json
{ "subject": { "account": "<account-id>" },
  "grant": { "preset": "developer" },
  "scope": { "project": "<project-id>" } }
```

Changes take effect on the next request. Anyone who loses read access to something they are streaming loses the stream within a second.

### Not found or forbidden

Something you cannot see anywhere answers **404**, as if it did not exist. Something you can see, but may not act on, answers **403**, naming the permission and where it is missing: "needs `deployments:create` on environment `production` of `shop`".

## Why may I, or why not? {#why}

`access.check` explains a decision. Ask about yourself, or (with `access:read`) about anyone:

```bash
ever-one access check deployments:create --environment <environment-id>
# allowed by binding `rb_…` (developer on project `shop`)

ever-one access check deployments:create --account <account-id> --environment <environment-id>
# missing `deployments:create` on environment `production` of `shop`; holders: Lee (role `owner`), …
```

`POST /v1/teams/{team}/access/check` takes `{ "permission", "subject"?, "scope"? }`. It answers:

- `allowed`, and `because`, a sentence like those above.
- `granted_by`: the role, or the binding with its id, subject, grant and scope.
- For a refusal seen by an `access:read` holder: up to ten `holders` and their total.

The CLI's `check` exits 0 when allowed and 1 when not, so a pipeline can ask before it deploys.

The answer explains a person's role and bindings. An API key's own scopes and the team's sign-in rules can narrow a single request further.

## Groups

A group gathers members and service accounts, so one binding covers them all. Groups are flat (no nesting), and a team has at most 200.

```bash
ever-one access groups create release --description "Ships production"
ever-one access groups add release --account <account-id>
ever-one access bind --group grp_… --preset deployer --environment <environment-id>
```

Putting someone in a group gives them everything its bindings grant, so it takes every permission those bindings give.

With [single sign-on](/platform/single-sign-on), a group can follow a group of your identity provider: set its `sso_group`. At every sign-in, each member's SSO-sourced memberships are replaced by the provider's `groups` claim. Memberships added by hand stay.

## Service accounts and deploy tokens

A **service account** is an identity for automation: no email, no sign-in, a guest of the team, and rights only from its bindings. In the audit log it appears as `service:<name>`.

```bash
ever-one access service-accounts create ci
ever-one access bind --service-account ci --preset deployer --project <project-id>
ever-one access tokens create ci --name deploy --expires-in-days 90
```

A **deploy token** (`oned_…`) is a service account's API key. Its key is shown **once**; store it in your CI's secrets.

- **Expiry:** 365 days by default, 730 at most. The team is warned 14, 7 and 1 day before.
- **Limits:** a token can be restricted to some scopes (`restrict`), to some networks (`allowed_cidrs`) and to a request rate (600 a minute by default).
- **Pause and resume:** `ever-one access tokens pause ci key_…` makes it answer 401 until you resume it.
- **Roll:** `ever-one access tokens roll ci key_… --overlap-minutes 60` issues a new secret. The old one keeps working for the overlap (up to 24 hours), so nothing breaks while you update CI.
- **Revoke:** `ever-one access tokens revoke ci key_…` ends it for good. Deleting the service account revokes all its tokens and removes its bindings.

Personal API keys (`one_…`, under **Account → API keys**) have the same `restrict`, pause, resume and roll, through `/v1/account/api-keys/{id}:pause`, `:resume` and `:roll`. A key never exceeds its owner: lowering someone's role narrows their keys on the next request.

## Keyless CI {#keyless-ci}

A CI job can deploy without any stored secret. Its provider's OpenID Connect token is exchanged for a 15-minute key of a service account, when one of that account's **trust rules** matches it.

A trust rule names an issuer, an audience (by default, your API's address) and claims as exact values or globs. It must pin the repository or project it trusts, with a literal owner: `acme/*` is allowed, `*/shop` and `*` are not. A service account holds at most 20 rules.

```bash
curl -s -X POST https://api.example.com/v1/teams/{team}/service-accounts/ci/federation \
  -H "Authorization: Bearer $ONE_API_KEY" -H "Content-Type: application/json" \
  -d '{"issuer":"https://token.actions.githubusercontent.com",
       "claims":{"repository":"acme/shop","ref":"refs/heads/main"}}'
```

In the job, exchange its token (RFC 8693, form-encoded):

```bash
curl -s -X POST https://api.example.com/v1/teams/token-exchange \
  -d grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  -d subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode subject_token="$CI_OIDC_TOKEN" \
  -d team=<team-id> -d service_account=ci
# { "access_token": "oned_…", "token_type": "Bearer", "expires_in": 900, … }
```

The issuer's keys come from its discovery document, and the token's signature, issuer, audience and times are checked. Every exchange is audited with the claims it matched. A refusal says what is wrong with the caller's own token. It never says whether the service account exists.

## Support access

Ever staff cannot see into a team without its permission. To help you, support **asks** for access: which projects, `viewer` or `operator`, why, and for how long (72 hours at most). A team owner approves or rejects it.

Approval creates bindings that expire by themselves. Every action staff take under them is audited with the grant's id. An owner can revoke the grant at any time. Without a grant, staff get 404 like anyone else.

## Second factors

Anyone can add a second factor to their account, from a browser session:

- **Passkeys** (WebAuthn): a device's built-in authenticator or a security key. `POST /v1/account/factors/passkey` returns the options for `navigator.credentials.create`, and `POST /v1/account/factors/{id}/confirm` takes the browser's answer.
- **An authenticator app** (TOTP). `POST /v1/account/factors/totp` returns the secret to scan, and `…/{id}/confirm` takes a first code.
- **Ten recovery codes**, created with your first factor. Each works once.

`GET /v1/account/factors` lists them, and `DELETE /v1/account/factors/{id}` removes one.

A second factor also counts as a recent sign-in, where an approval rule asks for one (see [Approvals](/platform/approvals)).

### Requiring a second factor {#require-second-factor}

An owner can require that every person in the team holds a second factor:

```bash
curl -s -X PUT https://api.example.com/v1/teams/{team}/second-factor \
  -H "Authorization: Bearer $ONE_API_KEY" -H "Content-Type: application/json" -d '{"required":true}'
```

- **Who can turn it on:** owners only, and only once they hold a factor themselves, so turning it on never locks out the person doing it.
- **Members without a factor:** they then get 403 `second-factor-required` from everything of the team's, through any session, key or workflow. The enrolment pages stay reachable.
- **Service accounts:** exempt.
- **Removing factors:** while a team requires one, nobody in it can remove their last factor. They add another first.

## Reference

| Action | REST | CLI |
|---|---|---|
| `access.check` | `POST /v1/teams/{team}/access/check` | `ever-one access check` |
| `access.bindings.list\|create\|delete` | `/v1/teams/{team}/bindings[/{id}]` | `ever-one access bindings\|bind\|unbind` |
| `access.groups.*` | `/v1/teams/{team}/groups[/{id}/members]` | `ever-one access groups …` |
| `access.service_accounts.*` | `/v1/teams/{team}/service-accounts` | `ever-one access service-accounts …` |
| `access.tokens.*` | `/v1/teams/{team}/service-accounts/{account}/tokens` | `ever-one access tokens …` |
| `access.federation.*` | `/v1/teams/{team}/service-accounts/{account}/federation` | — |
| — | `POST /v1/teams/token-exchange` | — |
| `access.support.*` | `/v1/teams/{team}/support-grants` | — |

Every action is also an MCP tool. Those that remove or revoke something are marked destructive, so an assistant asks before it runs them.
