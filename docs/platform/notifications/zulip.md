---
title: "Zulip"
description: "Ever One notifications to Zulip."
sidebar_position: 17
---

Posts each notice to a Zulip stream, in a topic per category or per condition.

## Set it up

Create a **bot** in Zulip's settings, subscribe it to the stream, and copy its email and API key. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Zulip** (`zulip`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `site` | yes |  | The organisation's URL. |
| `bot_email` | yes |  | The bot's email address. |
| `api_key` | yes | yes | The bot's API key. |
| `stream` | yes |  | The stream. |
| `topic` |  |  | `category` (default): a topic per category; `group`: a topic per condition. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add zulip "<name>" --config -` reads the fields as JSON from standard input.
