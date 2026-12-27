---
title: "Mattermost"
description: "Ever One notifications to Mattermost."
sidebar_position: 11
---

Posts to a Mattermost channel through an incoming webhook, in Slack's message shape.

## Set it up

In Mattermost, **Integrations → Incoming Webhooks → Add**; copy its URL. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Mattermost** (`mattermost`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The incoming webhook's URL. |
| `channel` |  |  | Post to this channel instead of the webhook's. |
| `username` |  |  | Post as this name. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add mattermost "<name>" --config -` reads the fields as JSON from standard input.
