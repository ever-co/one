---
title: "Telegram"
description: "Ever One notifications to Telegram."
sidebar_position: 19
---

Sends each notice to a Telegram chat, group or channel through a bot.

## Set it up

Create a bot with **@BotFather**, add it to the chat, and copy its token and the chat's id. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Telegram** (`telegram`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `token` | yes | yes | The bot's token. |
| `chat_id` | yes |  | A chat id, or `@channelusername`. |
| `api_url` |  |  | A self-hosted Bot API server. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

Telegram takes about one message a second per chat; Ever One paces itself to that. A forum group can get a topic per category.

From the CLI: `ever-one notifications channels add telegram "<name>" --config -` reads the fields as JSON from standard input.
