---
title: "Paging service"
description: "Ever One notifications to Paging service."
sidebar_position: 24
---

Opens an incident on a paging service that speaks Events API v2 when a condition opens, acknowledges it when the console's alert is acknowledged, and resolves it when the condition resolves. The service decides whom to page and when.

## Set it up

In the paging service, add an **Events API v2** integration to the service and copy its routing (integration) key. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Paging service** (`paging`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `endpoint` | yes |  | The paging service's Events API v2 URL. |
| `routing_key` | yes | yes | The service's routing (integration) key. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

A paging channel is sent every notice its rules take at once, alone: no grouping, digest or quiet hours, since its service owns those.

From the CLI: `ever-one notifications channels add paging "<name>" --config -` reads the fields as JSON from standard input.
