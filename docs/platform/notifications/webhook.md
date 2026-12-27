---
title: "Webhook"
description: "Ever One notifications to Webhook."
sidebar_position: 25
---

Posts each notice to any HTTP endpoint as [`ever.notice.v1`](./notice-schema) JSON, signed the Standard Webhooks way.

## Set it up

Run an endpoint that takes a POST and verifies the `webhook-id`, `webhook-timestamp` and `webhook-signature` headers with any Standard Webhooks library and the channel's `whsec_` secret. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Webhook** (`webhook`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `url` | yes |  | The endpoint's URL. |
| `secret` | yes | yes | A `whsec_` signing secret. |
| `headers` |  | yes | Extra headers, as a JSON object. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

A destination must be a public address (or one in the operator's allowed ranges on a self-hosted installation).

From the CLI: `ever-one notifications channels add webhook "<name>" --config -` reads the fields as JSON from standard input.
