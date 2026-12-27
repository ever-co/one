---
title: "API Introduction"
description: "The Ever One HTTP API: every route under /v1, described by the OpenAPI document each installation serves."
sidebar_position: 1
---

The console, the `ever-one` CLI and the MCP tools all use one HTTP API. Anything you can do in them, you can do with a request.

## Base URL

Every route lives under `/v1` on your installation's API address. The examples in these docs use `https://api.example.com`.

```text
https://api.example.com/v1
```

## The OpenAPI document

Each installation describes its own routes, the ones its enabled plugins serve, in an OpenAPI document:

```bash
curl -s https://api.example.com/v1/openapi.json
```

`GET /v1/plugins` lists the plugins the installation runs. `GET /v1/actions` lists the actions, and `POST /v1/actions/{name}` runs one.

## Authentication

Send a key as a bearer token:

```bash
curl -s https://api.example.com/v1/plugins -H "Authorization: Bearer $ONE_API_KEY"
```

A key is a personal API key (`one_…`, under **Account → API keys**) or a service account's deploy token (`oned_…`). A key never does more than its owner may, and it can be narrowed further. A CI job can also swap its provider's OpenID Connect token for a short-lived key. See [Access](/platform/access) for scopes, expiry, rolling and keyless CI.

## Health

| Route | Answers `200` when |
|-------|--------------------|
| `GET /healthz` | the process is up |
| `GET /readyz` | the database answers and every plugin is active (otherwise `503`) |

Neither route needs a key. With the operator's token, `/readyz` also names each plugin's state.
