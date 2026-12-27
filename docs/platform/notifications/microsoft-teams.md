---
title: "Microsoft Teams"
description: "Ever One notifications to Microsoft Teams."
sidebar_position: 14
---

Posts each notice to a Teams channel as an Adaptive Card, through a workflow's webhook.

## Set it up

In Teams, add the **Post to a channel when a webhook request is received** workflow to the channel; copy its URL. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Microsoft Teams** (`teams`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The workflow's webhook URL. It is the credential. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add teams "<name>" --config -` reads the fields as JSON from standard input.
