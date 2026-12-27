---
title: "Slack"
description: "Ever One notifications to Slack."
sidebar_position: 10
---

Posts each notice to a Slack channel through an incoming webhook: a coloured attachment with the title, summary, fields and a button to the console.

## Set it up

In Slack, add an **Incoming Webhook** to the workspace and pick its channel; copy the webhook URL. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Slack** (`slack`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The incoming webhook's URL. It is the credential. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

Slack takes about one message a second per webhook; Ever One paces itself to that.

From the CLI: `ever-one notifications channels add slack "<name>" --config -` reads the fields as JSON from standard input.
