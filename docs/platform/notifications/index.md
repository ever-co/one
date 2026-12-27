---
title: "Notifications"
description: "Where a team's notices go: channels, rules, people's own settings, devices, digests and the delivery log."
sidebar_position: 7
---

Ever One™ tells people what happened, where they already look. Every event the platform records (a deployment that failed, an alert that fired, a member who joined, a bill that is due) becomes a **notice**: a title, a summary, a few fields and a link back to the console. A team decides which notices go where with **channels** and **rules**; each person narrows what reaches them with their own **settings**.

## Channels

A channel is a destination. A team adds its channels under **Team → Notifications → Channels**.

| Kind | Where it goes |
|---|---|
| [In-app](./in-app) | Members' inboxes in the console (the bell). |
| [Email](./email) | Members' addresses, and fixed addresses once confirmed; through the installation's mail or the team's own server. |
| [Slack](./slack), [Mattermost](./mattermost), [Rocket.Chat](./rocket-chat), [Discord](./discord), [Microsoft Teams](./microsoft-teams), [Google Chat](./google-chat), [Lark](./lark), [Zulip](./zulip), [Matrix](./matrix), [Telegram](./telegram) | A chat channel or room. |
| [ntfy](./ntfy), [Gotify](./gotify), [Pushover](./pushover), [Apprise](./apprise) | Phones and desktops through a push service; Apprise reaches the services not built in. |
| [Paging service](./paging) | A paging service's incident, opened, acknowledged and resolved with the condition. |
| [Webhook](./webhook) | Any HTTP endpoint, signed. |
| [Browser](./browser-push) | A person's own browsers, even with the console closed. |

A channel's credentials (a webhook URL, a bot token, an API key) are **sealed** when saved and only ever shown masked (`…1234`). Changing a channel without retyping a credential keeps the one stored.

**Test** sends a sample notice through the channel now and shows what its service answered and how long it took. A channel whose service keeps refusing becomes **failing**; after five days it is **disabled**, and the team's owners are told. **Turn on** makes it active again.

## Rules

A rule sends notices to channels: **which** notices (categories such as `alerts` or `deployments`, single events, a least severity), **where** (projects, environments by id, name or kind, resources, labels), **to which** of the team's channels, and **when** (at once, in the digest, or both). Nothing chosen matches everything. The rules editor shows **who hears it**: each people channel's members and confirmed addresses.

Every team starts with default rules (production warnings and up to members and admins, anything critical to members, a deployment to whoever made it, billing to its managers, security to admins). They are the team's to edit; one deleted is not made again.

A people channel (in-app, email) reaches only the members who may see what a notice is about.

## Your own settings

Each person sets theirs on **Notifications → Settings** (`/notifications/settings`):

- **Per category**: as the team's rules send; nothing; the inbox only; inbox and email; or also on their devices.
- **Muted projects**: nothing about them reaches you.
- **Quiet hours**: notices wait for the end, then come as one catch-up digest; critical ones can still come at once.
- **Digest**: daily at a time, or hourly, in your time zone.
- **Devices**: the browsers that show your notifications; each with the least severity it receives.

## Noise control

- A **burst** (more than 20 notices to one channel within a minute) goes out as one summary.
- A condition's notices (an alert firing, then resolved) are **grouped**: its resolution follows the message that opened it; a notice that repeats is sent again only at a rule's repeat interval.
- A subject that **flaps** (opens and resolves over and over) goes quiet until it is stable.
- A **digest** gathers what a rule or your settings hold for later.

## Delivery log

**Team → Notifications → Delivery log** shows each delivery's notice, channel, status (`sent`, `failed`, `pending`, `suppressed`, `grouped`, `held`), attempts and the service's last answer. A delivery the service could not take now is tried again six times, over about eight and a half hours (after 5 s, 1 min, 5 min, 30 min, 2 h and 6 h, or when the service says); **Send again** sends a sent, failed or suppressed one again from its first attempt.

## From the CLI, the API and MCP

Every action of these pages is an action of the platform, so the CLI, the API and MCP reach them as the console does:

```bash
ever-one notifications channels list
ever-one notifications channels add slack "#shop-ops" --config -   # the webhook URL from standard input
ever-one notifications rules add "Production alerts" --channel nch_… --category alerts --min-severity warning --environment production
ever-one notifications test nch_…
ever-one notifications log --status failed
ever-one notifications prefs set --event deployment.failed=mute
```

The routes are under `/v1/notifications` (`channels`, `rules`, `deliveries`, `preferences`, `webpush`, `catalogue`); the actions are `notifications.channels.*`, `notifications.rules.*`, `notifications.deliveries.*`, `notifications.preferences.*`, `notifications.webpush.*`, `notifications.catalogue.list` and `notifications.digest.preview`. Managing a team's channels, rules and log needs `notifications:manage` (admins and owners); anyone manages their own settings and devices.

A notice's shape, as a webhook receives it, is the [notice schema](./notice-schema).
