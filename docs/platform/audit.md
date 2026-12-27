---
title: "Audit log"
description: "Everything that changed in a team, who did it, from where and on what: reading and filtering the log, a live tail, exports as JSON lines or CSV, and daily exports to storage with a manifest chain that shows a missing or edited day."
sidebar_position: 4
---

Every change in a team is recorded in its **audit log**, in the same transaction as the change itself: a change that is not recorded did not happen. The log is append-only: nothing in it is edited or deleted, by anyone.

## What an entry holds

| Field | Meaning |
|---|---|
| `at` | When it happened. |
| `actor` | Who: a person's account, `service:<name>` for a [service account](/platform/access#service-accounts-and-deploy-tokens), or `system`. |
| `action` | What, such as `deployments.created`, `access.binding_created` or `approval.overridden`. |
| `target` | What it was done to. |
| `project`, `environment`, `resource` | Where, when the change was inside a project. |
| `source` | How it came in: `console`, `api`, `assistant`, `schedule`, `system` and so on. |
| `request_id` | The request it was part of: the same `req_…` the API answered in `x-request-id`. |
| `client_net` | The caller's network, never their address: the /24 of an IPv4 address or the /48 of an IPv6 one. |
| `support_grant_id` | Set on everything Ever staff do under a [support grant](/platform/access#support-access). |
| `data` | The change's details. Never a secret, a token or a key. |

## Reading the log

Admins and owners read the whole log (`audit:read`). Anyone with the `view-sensitive` level on a project (a `developer`, `deployer` or `operator` binding there, for example) reads that project's entries only. Entries about the team itself (its members, roles, keys and settings) stay with admins and owners.

```bash
ever-one audit list --action access. --limit 50
ever-one audit list --project <project-id> --from 2026-11-01T00:00:00Z
ever-one audit list --before <entry-id>      # the next page
```

`GET /v1/teams/{team}/audit` takes the same filters: `actor`, `action` (a prefix: `access.` matches every access change), `project`, `environment`, `resource`, `source`, `from` and `to`. Results come newest first, at most 100 at a time; pass the last entry's id as `before` for the next page.

### A live tail

`after=<entry-id>` reads what came after an entry, oldest first. Polling with the last id you saw follows the log as it grows.

## Exporting

Admins and owners can take the log out (`audit:export`). A custom role may also grant it, but a role binding never does: an export reads everything its holder's role reaches.

```bash
ever-one audit export --project <project-id> --from 2026-11-01T00:00:00Z > shop-november.jsonl
ever-one audit export --format csv > audit.csv
```

`GET /v1/teams/{team}/audit/export?format=jsonl|csv&…` streams any range, with the same filters as the list.

- **JSON lines** keep every value exactly.
- **CSV** quotes every cell. A cell a spreadsheet would read as a formula (starting with `=`, `+`, `-`, `@`, a tab or a carriage return) gets a leading `'`, so it shows as text.

Each person may export 30 times an hour in each team, and every export is itself audited (`audit.exported`).

## Daily exports to storage

A team can have one **scheduled export**. Every day after 02:00 UTC, it writes the previous day's entries to storage:

- `audit/<team>/<YYYY-MM-DD>.jsonl.zst`: the day's entries, compressed.
- `audit/<team>/<YYYY-MM-DD>.manifest.json`: the object's row count, first and last entry, and SHA-256. It also holds `previous_manifest_sha256`, the SHA-256 of the day before's manifest.

Each manifest names the one before it, so the days form a **chain**: a day that is deleted, edited or replaced breaks it.

```bash
# Create it: the installation's own store…
curl -s -X POST https://api.example.com/v1/teams/{team}/audit/exports \
  -H "Authorization: Bearer $ONE_API_KEY" -H "Content-Type: application/json" \
  -d '{"destination":{"kind":"platform"}}'
```

The destination can also be **your own S3-compatible bucket**: `{"kind": "s3", "endpoint", "region", "bucket", "prefix", "path_style", "access_key_id", "secret_access_key"}`.

- **The secret:** stored encrypted and never shown again.
- **The endpoint:** must be a public `https` address.
- **Keys:** before anything is saved, a small `check.json` is written, so wrong keys are refused at once. `PATCH …/audit/exports/{id}` replaces the keys once the new ones can write there.

To move to another bucket, delete the export and make a new one. The days already written stay where they are.

### Checking the chain

`GET /v1/teams/{team}/audit/exports/{id}:verify` walks every day written and marks any whose object or manifest is missing, whose object does not match its manifest, or whose link does not match the day before.

### Runs and failures

- **Catching up:** the job runs every hour. An export that has stood still writes up to 7 missed days per run, so it catches up a week an hour.
- **Running by hand:** `POST …/audit/exports/{id}:run` writes any day that has ended. A day is written only once: one already in the chain is never replaced.
- **Failures:** a failed day stops the run, and the error shows on the export. Owners and admins are told once, when it starts failing; the next run tries again.

## Reference

| Action | REST | CLI |
|---|---|---|
| `audit.list` | `GET /v1/teams/{team}/audit` | `ever-one audit list` |
| `audit.export` | `GET /v1/teams/{team}/audit/export` | `ever-one audit export` |
| `audit.exports.list\|create\|delete` | `/v1/teams/{team}/audit/exports[/{id}]` | — |
| `audit.exports.run\|verify\|rotate` | `POST …/{id}:run`, `GET …/{id}:verify`, `PATCH …/{id}` | — |
