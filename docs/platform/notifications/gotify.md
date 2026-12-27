---
title: "Gotify"
description: "Ever One notifications to Gotify."
sidebar_position: 21
---

Sends each notice to a Gotify server, with a priority from its severity (critical 8, warning 5, info 2).

## Set it up

In Gotify, create an **application** and copy its token. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Gotify** (`gotify`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `server` | yes |  | The Gotify server's URL. |
| `token` | yes | yes | The application's token. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add gotify "<name>" --config -` reads the fields as JSON from standard input.
