---
title: "Discord"
description: "Ever One notifications to Discord."
sidebar_position: 13
---

Posts each notice to a Discord channel as an embed coloured by severity.

## Set it up

In the channel's settings, **Integrations → Webhooks → New Webhook**; copy its URL. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Discord** (`discord`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The channel webhook's URL. It is the credential. |
| `thread_id` |  |  | Post into this thread. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

Discord allows five messages every two seconds per webhook; Ever One paces itself to that.

From the CLI: `ever-one notifications channels add discord "<name>" --config -` reads the fields as JSON from standard input.
