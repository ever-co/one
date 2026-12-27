---
title: "Notice schema"
description: "ever.notice.v1: the JSON a webhook channel receives for each notice or digest."
sidebar_position: 2
---

A [webhook](./webhook) channel receives each notice as `ever.notice.v1` JSON, signed the Standard Webhooks way. The JSON Schema is served at `/v1/notifications/schema/notice.v1.json`.

```json
{
  "type": "ever.notice.v1",
  "notice": {
    "id": "ntc_01JF…",
    "event_type": "alert.firing",
    "category": "alerts",
    "severity": "warning",
    "title": "web CPU is firing",
    "summary": "CPU of res_web at 97 %",
    "fields": [
      { "label": "Value", "value": "97" },
      { "label": "Threshold", "value": "80" }
    ],
    "links": [{ "label": "View in Ever One", "url": "https://one.example.com/alerts" }],
    "workspace": "01JE…",
    "project": "prj_…",
    "environment": "env_…",
    "resource": "res_web",
    "actor": null,
    "occurred_at": "2026-12-01T09:00:00Z",
    "dedupe_key": "…",
    "group_key": "…",
    "state": "open"
  }
}
```

A digest sends `"digest": [ …notices… ]` in place of `"notice"`.

## Which events

Each part of the platform declares the events it notifies about, with their category, default severity and the fields they show. The installation lists them all: `GET /v1/notifications/catalogue`, or `ever-one call notifications.catalogue.list`.

| Field | |
|---|---|
| `id` | The notice's id. The same event always makes the same notice. |
| `event_type`, `category` | What happened (`deployment.failed`) and its kind (`deployments`). |
| `severity` | `info`, `success`, `warning` or `critical`. |
| `title`, `summary` | At most 120 and 500 characters, plain text. |
| `fields` | At most 10 `{label, value}` pairs, only those the event allows. |
| `links` | At most 3 `{label, url}`; the console's own page first. |
| `workspace`, `project`, `environment`, `resource`, `actor` | Where it happened and who did it (ids; `null` when not about one). |
| `occurred_at` | When, RFC 3339. |
| `dedupe_key`, `group_key` | The condition it is about: an alert's firing and its resolution share them. |
| `state` | `open`, `resolved`, or `none` for an event that is not a condition. |
| `covers` | A summary's event types (a discovery scan's findings), when it stands for several. |
