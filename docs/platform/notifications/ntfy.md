---
title: "ntfy"
description: "Ever One notifications to ntfy."
sidebar_position: 20
---

Publishes each notice to an ntfy topic, with a priority from its severity and a link to the console.

## Set it up

Pick a topic on ntfy.sh or your own ntfy server; on a protected server, create an access token. Then, under **Team → Notifications → Channels**, **Add channel** of kind **ntfy** (`ntfy`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `server` | yes |  | The ntfy server's URL. |
| `topic` | yes | yes | The topic. On a public server its name is all a reader needs, so it is kept as a secret. |
| `token` |  | yes | An access token. |
| `username` |  | yes | A user name, instead of a token. |
| `password` |  | yes | Its password. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add ntfy "<name>" --config -` reads the fields as JSON from standard input.
