---
title: "Lark"
description: "Ever One notifications to Lark."
sidebar_position: 16
---

Posts each notice to a Lark (Feishu) group through a custom bot, as an interactive card.

## Set it up

In the group, add a **Custom Bot**; copy its webhook URL and, if you turn signature verification on, its secret. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Lark** (`lark`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes | yes | The bot's webhook URL. It is the credential. |
| `secret` |  | yes | The bot's signing secret, when signature verification is on. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add lark "<name>" --config -` reads the fields as JSON from standard input.
