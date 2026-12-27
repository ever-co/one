---
title: "Rocket.Chat"
description: "Ever One notifications to Rocket.Chat."
sidebar_position: 12
---

Posts to a Rocket.Chat channel through an incoming webhook, in Slack's message shape.

## Set it up

In Rocket.Chat, **Administration → Integrations → New → Incoming**; copy its URL. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Rocket.Chat** (`rocketchat`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The incoming webhook's URL. |
| `channel` |  |  | Post to this channel instead of the webhook's. |
| `username` |  |  | Post as this name. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add rocketchat "<name>" --config -` reads the fields as JSON from standard input.
