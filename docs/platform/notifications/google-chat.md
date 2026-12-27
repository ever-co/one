---
title: "Google Chat"
description: "Ever One notifications to Google Chat."
sidebar_position: 15
---

Posts each notice to a Google Chat space as a card.

## Set it up

In the space, **Apps & integrations → Webhooks → Add webhook**; copy its URL. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Google Chat** (`googlechat`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The space's webhook URL. It carries its key and token. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

Google Chat takes about one message a second per space; Ever One paces itself to that.

From the CLI: `ever-one notifications channels add googlechat "<name>" --config -` reads the fields as JSON from standard input.
