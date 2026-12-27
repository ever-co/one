---
title: "Pushover"
description: "Ever One notifications to Pushover."
sidebar_position: 22
---

Sends each notice to Pushover. A critical notice is an emergency, repeated every minute for an hour until acknowledged.

## Set it up

Copy your user (or group) key, and create an application for its API token. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Pushover** (`pushover`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `user_key` | yes | yes | The user's or the group's key. |
| `app_token` | yes | yes | The application's API token. |
| `sound` |  |  | A sound's name. |
| `device` |  |  | Only this device of the user's. |
| `api_url` |  |  | Another server speaking the same API. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add pushover "<name>" --config -` reads the fields as JSON from standard input.
