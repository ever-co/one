---
title: "Apprise"
description: "Ever One notifications to Apprise."
sidebar_position: 23
---

Sends each notice through an Apprise API server, which reaches the many services Ever One does not build in (SMS gateways, Signal and others).

## Set it up

Run an Apprise API server; either store your services' Apprise URLs under a key there, or give the URLs here. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Apprise** (`apprise`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `server` | yes |  | The Apprise API server's URL. |
| `key` |  |  | A configuration key the server keeps URLs under. |
| `tag` |  |  | Only the key's URLs with this tag. |
| `urls` |  | yes | Apprise URLs to send through, instead of a key. |
| `username` |  | yes | For a server behind basic authentication. |
| `password` |  | yes | Its password. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add apprise "<name>" --config -` reads the fields as JSON from standard input.
