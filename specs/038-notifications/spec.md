# Spec H17: Notifications — channels, the hosting event catalogue, routing, digests and quiet hours

**Parents:** [H16](../037-observability/spec.md) (alerts, uptime), [H02](../023-durable-programs/spec.md) decision 8
(`NeedsHuman` → an owner notification) and plan §2 (`notify_owner()`), every spec that emits a hosting event (§3.3),
D-H0 ([H01](../022-resource-model/spec.md) §0).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The `notify` contract**: the notice model, the `NotifyChannel` trait and registry, the `NotifyEvents` catalogue slot | new `crates/contracts/notify` (T1) |
| **Channel providers**: in-app and email (`notifications` + the `mail` contract), signed webhook (`webhooks`), Slack, Mattermost, Rocket.Chat, Discord, Microsoft Teams, Google Chat, Lark/Feishu, Zulip, Matrix, Telegram, ntfy, Gotify, Pushover, Apprise, browser Web Push, Events-API-v2 paging, fake | `notifications`, `webhooks` (extended); new plugins `notify-chat`, `notify-push`, `notify-paging`, `notify-fake` |
| **The hosting event catalogue** (≈ 130 events in 20 categories, including every event the other hosting specs emit) | `EventSpec` declarations by each producing plugin; §3.3 |
| **Routing**: team and personal rules by project, environment, resource, category, event and severity | `notifications` (`p_notifications.channels`, `rules`, `preferences`) |
| **Delivery**: durable jobs, retries, rate limits, delivery log, tests, auto-disable | `notifications` (`notify.deliver`, `p_notifications.deliveries`) |
| **Noise control**: repeat intervals, grouping, flapping, acknowledgements | `notifications` |
| **Digests and quiet hours** | `notifications` (program `notifications.digest`) |
| **Console**: team channels and rules, personal preferences and devices, delivery log | `packages/plugins/notifications` |

## 2. User scenarios

1. **A CPU alert reaches Slack (P1).** An admin adds a Slack channel (incoming webhook), presses Test
   (a sample notice arrives), adds a rule "alerts, warning and up, project `shop` production → #shop-ops". H16's alert
   fires; the message shows the resource, the value, a chart link and a "View in Ever One" button; on resolution a
   green follow-up arrives. *Test:* `notify-fake` and a local Slack-shaped fixture; render goldens.
2. **Routing by project and environment (P1).** `deployment.failed` in `shop/production` goes to #shop-alerts and to
   admins by email; the same event in `shop/staging` reaches only the deployer in-app. *Test:* routing matrix.
3. **Quiet hours and a digest (P1).** A user sets quiet hours 22:00–07:00 Europe/Berlin and a daily digest at 08:00. A
   warning at 23:00 is held and appears in the 07:00 catch-up digest; a critical at 23:30 arrives immediately.
   *Test:* fake clock across a DST change.
4. **A broken channel (P2).** A Telegram bot is removed from its group; deliveries fail with 403; after 5 days the
   channel is disabled and admins are told in-app and by email. *Test:* fixture returning 403, fake clock.
5. **Noise (P1).** A nightly backup fails six nights running: one notice the first night, one reminder per day (repeat
   interval 24 h), one recovery notice when it succeeds. Twelve nodes become unreachable within a minute after a
   provider outage: one grouped message lists them. *Test:* fake clock.
6. **A phone (P2).** A user installs the console as an app on the phone and turns on push for critical events; a
   failed production deploy arrives as a push notification that opens the deployment. *Test:* Web Push against a
   local push-service fixture with RFC 8291 vectors.

## 3. Decisions

### 3.1 The contract

1. **`crates/contracts/notify`** (T1, depends on `core`): `Notice { id, event_type, category, severity:
   info|success|warning|critical, title (≤ 120 chars), summary (≤ 500, plain text), fields: [(label, value)] (≤ 10),
   links: [(label, url)] (≤ 3, the console deep link first), workspace, project?, environment?, resource?, actor?,
   occurred_at, dedupe_key, group_key, state: open|resolved|none }`. `NotifyChannel`: `kind()`, `config_schema()` (JSON
   Schema), `secret_fields()`, `validate(&config)`, `render(&Notice, &RenderCx) -> Payload`, `render_digest(&[Notice])`,
   `send(&Payload, &ResolvedConfig, idempotency_key) -> Result<Sent, NotifyError>`, `limits() -> RateLimit`.
   `NotifyError::{Transient { retry_after }, Permanent(reason), Unauthorized, Gone}`. Registry `NotifyChannels`
   (many providers). Catalogue slot `NotifyEvents`: `EventSpec { event_type, category, default_severity, title and
   summary templates, fields (allow-list), default_on, resolved_by: Option<event_type>, dedupe_by: [field] }`.
2. **Producers do not change how they emit.** Events stay outbox events (`OutboxWriter::append` in the domain
   transaction); a producer only declares an `EventSpec` per type at `init`. The `notify.requested` seam stays for
   ad-hoc notices. No plugin depends on `notifications` (constitution I).
3. **Content rule:** a notice carries only the event's allow-listed fields: never a secret value, a variable value, a
   log body or project content (constitution III). Links point to the console; text names "Ever One" (R132) or the
   self-hosted instance name; provider names appear only in each provider's own settings UI (R18).
4. **Outbound safety:** every provider calls out through `crates/outbound::public` (https only, public addresses only,
   no redirects, 10 s timeout, request ≤ 64 KiB). Self-hosters may allow private CIDRs for LAN servers (ntfy, Gotify,
   Mattermost, Matrix, Apprise) with `notifications.private_hosts` (operator config, default empty).
5. **Credentials** (webhook URLs, bot tokens, API keys, SMTP passwords, routing keys) are sealed with `ONE_SEAL_KEYS`
   (AAD `notify:<channel id>`, a `sealed_columns` entry) and never returned by any surface (shown as `…last4`).

### 3.2 Channels

6. **Kinds and their rendering:**

| Kind | Plugin | Configuration | Rendering and specifics |
|---|---|---|---|
| `in_app` | `notifications` | — | inbox item, live bell |
| `email` | `notifications` | recipients (people by role/permission, or fixed addresses confirmed by link), transport | HTML + text per category; `Message-ID`/`In-Reply-To` per `group_key` |
| `webhook` | `webhooks` | URL, custom headers (sealed) | JSON `ever.notice.v1`, Standard Webhooks signature, `webhooks`' retry and log |
| `slack` | `notify-chat` | incoming webhook URL | Block Kit (header, fields, context, link buttons), severity colour |
| `mattermost`, `rocketchat` | `notify-chat` | webhook URL, channel/username override | Slack-compatible `text` + `attachments` |
| `discord` | `notify-chat` | webhook URL, thread id | embeds (title, fields, colour, timestamp, url) |
| `teams` | `notify-chat` | Teams workflow webhook URL | Adaptive Card 1.5 |
| `googlechat` | `notify-chat` | space webhook URL | cardsV2; `threadKey` = `group_key` (replies thread) |
| `lark` | `notify-chat` | bot webhook URL, signing secret | interactive card; HMAC-SHA256 timestamp signature |
| `zulip` | `notify-chat` | site URL, bot email, API key, stream | topic = category or `group_key` |
| `matrix` | `notify-chat` | homeserver URL, access token, room id | `m.room.message` with HTML `formatted_body`; txn id = idempotency key |
| `telegram` | `notify-chat` | bot token, chat id, topic id per category | HTML parse mode; `message_thread_id` per category |
| `ntfy` | `notify-push` | server URL, topic, token or basic auth | title, priority (critical 5 … success 2), tags, click URL |
| `gotify` | `notify-push` | server URL, app token | priority (critical 8, warning 5, info 2), markdown extras, click URL |
| `pushover` | `notify-push` | user key, app token, sound | critical → emergency priority (retry 60 s, expire 3,600 s), url |
| `apprise` | `notify-push` | Apprise API server URL, config key or URLs | reaches services not built in (SMS gateways, Signal, others) |
| `webpush` | `notify-push` | per-account browser subscriptions | RFC 8291 `aes128gcm` + VAPID (RFC 8292) on RustCrypto `p256`/`hkdf`/`aes-gcm` (MIT/Apache-2.0); ≤ 3 KiB; TTL 24 h; 404/410 removes the subscription |
| `paging` | `notify-paging` | Events API v2 routing key, endpoint | `trigger` on open (critical by default), `resolve` on resolution, `acknowledge` from `observe.alerts.ack`; `dedup_key` = `group_key` |
| `fake` | `notify-fake` | fault profile | records payloads; injects 429, 5xx, timeouts, 401 |

7. **Email transport:** the installation's `mail` transport by default. A workspace may send through its own SMTP
   server or its own Resend account: the `mail` contract gains `Message.via: Option<TransportOverride { transport,
   config_ref }>` and `Message.headers` (both optional, additive); `mail-smtp` and `mail-resend` honour them. Fixed
   addresses receive a confirmation link first; unconfirmed addresses get nothing (no relaying spam).
8. **Generic webhook vs. hosting event webhooks:** the `webhook` channel delivers **notices** (`ever.notice.v1`,
   JSON Schema served at `/v1/notifications/schema/notice.v1.json`, one documented example per event). Adding raw
   hosting event types to `webhooks`' `CATALOGUE` for programmatic consumers is H36's.
9. **Anything else** reaches users through `apprise` or the signed webhook; SMS and voice providers are later.

### 3.3 The hosting event catalogue

10. Categories, events (producer spec) and defaults; severity in brackets is the default, `·` marks events on in the
    default rules (decision 15):

| Category | Events |
|---|---|
| `deployments` | `deployment.started` [info], `deployment.succeeded` [success]·, `deployment.failed` [critical in production, else warning]·, `deployment.rolled_back` [warning]·, `deployment.rollback_failed` [critical]·, `deployment.waiting_approval` [info]· (to approvers), `deployment.rejected` [info], `deployment.canceled` [info], `deployment.queued` [info], `deployment.approved` [info], `deployment.superseded` [info], `deployment.skipped` [info]; `config.drifted` [info]· (the resource's `config_change: notify` policy, H09 decision 23) (H09, H10, H23) |
| `approvals` | `approval.requested` [info]· (to eligible approvers), `approval.approved` [info], `approval.rejected` [info], `approval.expired` [warning]· (to the requester), `approval.voided` [info], `approval.overridden` [warning]· (to approvers and workspace owners) (H23) |
| `sources` | `source.unavailable` [warning]· (repository gone or access revoked; triggers paused) (H08) |
| `builds` | `build.failed` [warning]·, `build.succeeded` [success], `build.canceled` [info] (H11) |
| `runtime` | `resource.degraded` [warning]·, `resource.crash_loop` [critical]·, `resource.recovered` [success] (resolves both), `process.oom_killed` [warning]·, `pool.unschedulable` [warning]·, `pool.node_lost` [critical]·, `resource.scaled` [info], `resource.woke` [info], `kubernetes.drift` [warning] (H03, H05, H07, H26) |
| `nodes` | `node.unreachable` [critical]·, `node.reachable` (resolves), `node.disk_pressure` [warning]·, `node.bootstrap_failed` [warning]·, `node.host_key_changed` [critical]·, `node.agent_outdated` [info], `node.agent_update_failed` [warning]·, `node.updates_pending` [info], `server.missing` [warning]·, `server.orphan_found` [info], `vmhost.unavailable` [critical]· (owner of the host; `vmhost.available` resolves) (H04, H05, H27, H30, H31) |
| `volumes` | `volume.usage_high` [warning, 80 %]·, `volume.full` [critical, 95 %]· (H13) |
| `domains` | `certificate.issued` [success], `certificate.renewal_failed` [critical]·, `certificate.expiring` [warning, at 30/14/7 days]·, `domain.verified` [success], `domain.failed` [warning]·, `dns.record_conflict` [warning]· (H06) |
| `databases` | `database.down` [critical]·, `database.up` (resolves), `database.failover` [warning]·, `database.credentials_rotated` [info], `database.upgrade_failed` [critical]·, `database.upgrade_succeeded` [success], `database.read_only` [critical]·, `database.version_eol` [warning]·, `database.archiving_failing` [critical]·, `database.archiving_recovered` (resolves), `database.base_backup_overdue` [warning]·, `database.cdc_resync_needed` [warning]· (H14, H29) |
| `backups` | `backup.failed` [critical]·, `backup.missing` [warning]·, `backup.verification_failed` [critical]·, `backup.succeeded` [success], `restore.failed` [critical]·, `restore.succeeded` [success], `backup.object_missing` [critical]·, `backup.destination_unhealthy` [warning]·, `backup.not_offsite` [warning]·, `backup.instance_failed` [critical] (staff) (H15) |
| `jobs` | `job.failed` [warning]·, `job.recovered` [success] (resolves), `job.disabled` [warning]·, `job.succeeded` [success], `job.missed` [warning]· (H19) |
| `alerts` | `alert.pending` [info], `alert.firing` [rule severity]·, `alert.resolved` (resolves), `alert.flapping` [warning]· (H16) |
| `uptime` | `uptime.down` [critical]·, `uptime.up` (resolves), `uptime.tls_expiring` [warning]· (H16) |
| `previews` | `preview.created` [info], `preview.ready` [success], `preview.failed` [warning]·, `preview.limited` [warning]·, `preview.pending_approval` [info]· (to approvers), `preview.sleeping` [info], `preview.destroyed` [info] (H12) |
| `tenants` | `app_tenant.failed` [warning]·, `app_tenant.rollout_halted` [critical]·, the other `app_tenant.<state>` transitions [info] (H20) |
| `billing` | `billing.cap_75` [warning]·, `billing.cap_90` [warning]·, `billing.paused` [critical]·, `billing.resumed` [info], `budget.threshold` [warning]·, `quota.near` [info], `quota.reached` [warning]· (H24) |
| `security` | `terminal.session_opened` [info; warning on protected environments]·, `security.vulnerability_exploited` [warning]·, `security.drift` [info], `security.ip_banned` [info], `security.ip_unbanned` [info], `security.quarantined` [critical]· (to owners), `security.quarantine_lifted` [info]·, `staff.hosting_action` [warning]· (to owners), `cluster.break_glass` [warning]· (to owners), `token.expiring` [warning]· (H18, H23, H28, H30) |
| `platform` | `program.overdue` [warning]·, `program.needs_human` [warning]·, `instance.update_available` [info], `instance.upgrade_started` [info], `instance.upgrade_succeeded` [success], `instance.upgrade_failed` [critical]·, `instance.rolled_back` [warning]·, `instance.settings_changed` [info], `instance.maintenance_changed` [info], `instance.break_glass` [warning]· (H02, H35); staff only: `vms.capacity_short` [warning]· (H31), `objects.scrub_findings` [warning]· (H34); `kms.key_rotated` [info] (H34); `notifications.channel_disabled` [warning]· (this spec) |
| `imports` | `import.planned` [info], `import.applied` [success], `import.failed` [warning]·, `export.ready` [success]·, `export.failed` [warning]·, `server.transferred` [info] (H37) |
| `team` | the existing `member.*` and `team.transferred` (in-app, unchanged) |

11. **A producer that is not there** never emits its events; the catalogue lists only declared `EventSpec`s at runtime
    (`GET /v1/notifications/catalogue`), so the console never offers an event that cannot fire.

### 3.4 Routing

12. **Channels** are owned by a workspace (team channels, `notifications:manage`) or by an account (personal: own email,
    in-app, Web Push devices, own ntfy/Pushover/Telegram/Matrix). Team `in_app` and `email` channels address **people**:
    the members holding a role or permission who may read the subject (`TenancyAuthorizer`; per-environment bindings
    from H23 when present); personal channels address the account itself.
13. **Rules** (`p_notifications.rules`): owner (workspace or account), scope (projects, environments by name or kind,
    resources, labels), match (categories, event types, minimum severity, `actor_is_me` for personal rules), channels,
    delivery `immediate | digest | both`, enabled. A notice goes to the union of the channels of every matching rule,
    once per channel.
14. **Personal preferences** (`p_notifications.preferences`): per category or event `mute | in_app | in_app+email |
    +push`, per-project mute, quiet hours, digest time and timezone. They narrow what team rules send to that person's
    `in_app`/`email`; they never change team chat channels.
15. **Default team rules** (created with the workspace, editable): (a) production, warning and up → in-app to members
    with access + email to admins and owners; (b) other environments, critical → in-app to members with access;
    (c) `deployment.*` → in-app to the actor; (d) `billing` → in-app + email to holders of `billing:manage`; (e)
    `security`, warning and up → in-app + email to admins and owners; (f) `platform` `needs_human` → the program's owner.
16. **Test:** `notifications.channels.test` sends a sample notice of a chosen event through the real path and shows the
    provider's status code and latency.

### 3.5 Delivery

17. **Pipeline:** the consumer renders the notice from its `EventSpec`, resolves rules and, in one transaction, writes
    inbox items, one `p_notifications.deliveries` row per (notice, channel) (`UNIQUE`), and the `notify.deliver` jobs
    (or digest items). The notice id derives from the outbox event id, so a replay is a no-op.
18. **Retries:** 0 s, 5 s, 1 min, 5 min, 30 min, 2 h, 6 h, honouring `Retry-After`; `Unauthorized`/`Gone` stop at once
    and mark the channel `failing`; a channel failing for 5 days is disabled (`webhooks`' rule) and
    `notifications.channel_disabled` goes to admins in-app and by email.
19. **Rate limits** per channel (token bucket from `limits()`: Slack 1/s, Discord 5 per 2 s, Telegram 1/s per chat and
    20/min per group, others 5/s); more than 20 notices for one channel within a minute collapse into one "N more"
    summary message.
20. **Delivery log:** 30 days per channel (status, attempts, response code, first 2 KiB of the response, latency), with
    replay; topic `notifications-admin:<workspace>` carries delivery status (allow-listed fields).

### 3.6 Noise control

21. **Repeat interval** per (channel, `dedupe_key`): the first occurrence goes at once; repeats within the interval
    (default 24 h; firing alerts 4 h, overridable per rule) are counted and not sent; a resolving event (`resolved_by`)
    is sent once; an acknowledged alert is not repeated.
22. **Grouping:** notices with the same `group_key` within 60 s go out as one message per channel listing the subjects.
23. **Flapping:** `alert.flapping` (H16) and a subject toggling between an event and its resolution more than 4 times in
    30 minutes produce one notice, then silence until stable for 15 minutes.

### 3.7 Digests and quiet hours

24. **Digests:** notices routed with `delivery: digest` (never `critical`) wait in `p_notifications.digest_items`; the
    `notifications.digest` program sends per (owner, channel) hourly at :00 or daily at the chosen local time, sorted
    by severity then project, at most 40 items plus a link; empty digests are not sent.
25. **Quiet hours** (account: timezone, start, end, days; team channels may have their own): `critical` passes when
    `critical_bypass` is on (default); everything else is held and sent as a catch-up digest when quiet hours end.
26. **On-call rotations** are not built: the `paging` channel hands critical notices to an external paging service.

### 3.8 Surfaces

27. **Permissions:** `notifications:manage` (team channels, rules, delivery log; admins and owners by default); a
    signed-in person manages their own preferences, personal channels and devices.
28. **Actions** (REST, CLI, MCP, assistant, console): `notifications.channels.create|update|delete|test|enable`,
    `notifications.rules.create|update|delete`, `notifications.preferences.get|update`,
    `notifications.webpush.subscribe|unsubscribe`, `notifications.deliveries.list|replay`,
    `notifications.catalogue.list`, `notifications.digest.preview`. REST `/v1/notifications/{channels,rules,preferences,
    webpush,deliveries,catalogue}`; CLI `ever-one notifications channels|rules|prefs|test|log`; console: Team →
    Notifications (channels, rules, log), Account → Notifications (preferences, quiet hours, devices), the inbox.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/notify` | T1 | new: `Notice`, `NotifyChannel`, `NotifyChannels`, `EventSpec`, `NotifyEvents`, render helpers, conformance scenarios |
| `crates/contracts/mail` | T1 | `Message.via`, `Message.headers` (optional, additive) |
| `crates/plugins/notifications` | T4 | router, rules, preferences, deliveries, digests, quiet hours; `in_app` and `email` providers; catalogue API |
| `crates/plugins/webhooks` | T4 | `webhook` notify provider over its signing and delivery |
| `crates/plugins/mail-{smtp,resend}` | T4 | honour `via` and `headers` |
| `crates/plugins/{notify-chat,notify-push,notify-paging,notify-fake}` | T4 | new providers (§3.2) |
| producing plugins (H02–H35) | T4 | one `EventSpec` per event type they emit (each delivered with its own spec) |
| `packages/plugins/notifications` | — | channel forms (schema-driven), rules editor, preferences, devices, delivery log |

## 5. Acceptance criteria

- **A-H17-1** Every existing inbox test passes; `notify.requested` creates inbox items.
- **A-H17-2** Each provider passes the `notify` conformance suite against local fixtures: render goldens per event
  family, send, `429` with `Retry-After` honoured, `401/403/404/410` → permanent, idempotency where the API has it
  (Matrix txn id, Events API `dedup_key`).
- **A-H17-3** The routing matrix (scope × severity × channel × preference) matches the expected recipients; a
  non-matching control rule receives nothing.
- **A-H17-4** No payload contains a secret, a variable value or a log body (planted values in env, logs and events;
  payload scan; a deliberately leaking template proves the scan fails).
- **A-H17-5** Every provider refuses private, loopback and link-local addresses and redirects (control: an allow-listed
  CIDR reaches a LAN fixture).
- **A-H17-6** Credentials are sealed at rest and absent from every API response (database and response scans with a
  planted credential; control: an unsealed test column is detected).
- **A-H17-7** Repeat intervals, grouping and flapping behave as decisions 21–23 under the fake clock.
- **A-H17-8** Digests and quiet hours deliver at the right local times across a DST change; criticals bypass.
- **A-H17-9** A channel failing 5 days is disabled and admins are notified (fake clock).
- **A-H17-10** A worker killed mid-delivery loses no delivery; channels with idempotency receive no duplicate.
- **A-H17-11** Scenario 1: H16's CPU alert reaches the Slack-shaped fixture within 6 minutes end to end.
- **A-H17-12** Web Push payloads decrypt with RFC 8291's test vectors; a `410` removes the subscription.
- **A-H17-13** A workspace SMTP override sends through a local SMTP fixture; unconfirmed fixed addresses receive nothing.
- **A-H17-14** 10,000 notices/min across 1,000 channels: enqueue-to-send p99 ≤ 5 s excluding provider latency.
- **A-H17-15** Every action is reachable from REST, CLI and MCP (the surface-parity test).

## 6. Not in this spec

Raw hosting event types in `webhooks`' catalogue (H36); pull-request comments and commit statuses (H10, H12); alert rule
definitions (H16); on-call schedules, SMS and voice providers (later; Apprise covers many); native mobile apps (later);
public status pages (later); i18n of notice text (later).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H17-1 | Default team routing | As decision 15 says (production warnings to everyone with access in-app, email to admins). |
| Q-H17-2 | Repeat interval for repeated failures | 24 h; firing alerts 4 h. |
| Q-H17-3 | A public ntfy server by default | None; the user enters a server URL. |
| Q-H17-4 | Workspace-owned mail credentials | Allowed (SMTP and Resend), sealed; the installation transport stays the default. |
| Q-H17-5 | Web Push keys | One VAPID key pair per installation (sealed), subject `ONE_VAPID_SUBJECT`. |
| Q-H17-6 | Grouping window | 60 s. |
| Q-H17-7 | A disabled team channel | Falls back to email: subsequent notices for its rules go to admins by email until it is re-enabled. |
| Q-H17-8 | Per-plan limits on channels and rules | Channels 5/50/500, rules 10/100/1,000 (Hobby/Pro/Enterprise; H24 quotas). |

## 8. Constitution check

I (a `notify` contract with many providers and a fake; producers only declare specs; no sibling edges) ✓ · II (RustCrypto
for Web Push instead of an MPL crate; lettre; no new copyleft) ✓ · III (allow-listed fields only; credentials sealed) ✓
· IV (inbox and delivery status live) ✓ · V (A-H17-14) ✓ · VI ✓ · VII (controls on every absence assertion) ✓ · VIII
(in-app and email need nothing new; every other provider optional) ✓ · IX (A-H17-15) ✓ · XI ✓ · XII ✓ · XIII (D-H0;
the existing inbox unchanged) ✓. Vendor-neutral copy: provider names only in each provider's own settings UI.
