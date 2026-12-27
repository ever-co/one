# Plan H17: notifications

Spec: [spec.md](spec.md). Constitution check: spec §8.

## 1. Data model (`p_notifications`, owned by `notifications`; `items` unchanged)

```sql
CREATE TABLE p_notifications.channels (
  id TEXT PRIMARY KEY,                     -- nch_<ulid>
  workspace_id TEXT, account_id TEXT,      -- exactly one is set
  kind TEXT NOT NULL, name TEXT NOT NULL,
  config JSONB NOT NULL,                   -- non-secret fields only
  secret_sealed TEXT,                      -- sealed_columns (AAD notify:<id>)
  quiet_hours JSONB,                       -- team channels may have their own
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','failing','disabled')),
  failing_since TIMESTAMPTZ, disabled_reason TEXT,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK ((workspace_id IS NULL) <> (account_id IS NULL))
);
CREATE TABLE p_notifications.email_addresses (channel_id TEXT NOT NULL REFERENCES p_notifications.channels(id)
  ON DELETE CASCADE, address TEXT NOT NULL, token_hash TEXT, confirmed_at TIMESTAMPTZ, PRIMARY KEY (channel_id, address));
CREATE TABLE p_notifications.rules (
  id TEXT PRIMARY KEY,                     -- nrl_<ulid>
  workspace_id TEXT, account_id TEXT, name TEXT NOT NULL,
  scope JSONB NOT NULL DEFAULT '{}',       -- {projects[], environments[] (names|kinds), resources[], labels{}}
  match JSONB NOT NULL,                    -- {categories[], events[], min_severity, actor_is_me}
  channel_ids TEXT[] NOT NULL, delivery TEXT NOT NULL DEFAULT 'immediate'
    CHECK (delivery IN ('immediate','digest','both')),
  repeat_interval_s INT, builtin TEXT, enabled BOOLEAN NOT NULL DEFAULT true,
  created_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_notifications.preferences (account_id TEXT PRIMARY KEY, per_event JSONB NOT NULL DEFAULT '{}',
  muted_projects TEXT[] NOT NULL DEFAULT '{}', quiet_hours JSONB, digest JSONB NOT NULL DEFAULT
  '{"cadence":"daily","at":"08:00"}', timezone TEXT NOT NULL DEFAULT 'UTC', updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_notifications.notices (
  id TEXT PRIMARY KEY,                     -- derived from the outbox event id (replay = no-op)
  workspace_id TEXT NOT NULL, event_type TEXT NOT NULL, category TEXT NOT NULL, severity TEXT NOT NULL,
  subject JSONB NOT NULL, body JSONB NOT NULL,   -- the rendered Notice (allow-listed fields only)
  dedupe_key TEXT NOT NULL, group_key TEXT NOT NULL, state TEXT NOT NULL, occurred_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE p_notifications.deliveries (
  id TEXT PRIMARY KEY, notice_id TEXT NOT NULL REFERENCES p_notifications.notices(id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES p_notifications.channels(id) ON DELETE CASCADE, workspace_id TEXT,
  status TEXT NOT NULL DEFAULT 'pending'
    CHECK (status IN ('pending','sent','failed','suppressed','grouped','held')),
  suppressed_reason TEXT, attempts INT NOT NULL DEFAULT 0, last_status INT, last_response TEXT, last_error TEXT,
  latency_ms INT, next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(), created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (notice_id, channel_id)
);
CREATE TABLE p_notifications.throttle (channel_id TEXT NOT NULL, dedupe_key TEXT NOT NULL, last_sent_at TIMESTAMPTZ
  NOT NULL, suppressed INT NOT NULL DEFAULT 0, transitions JSONB NOT NULL DEFAULT '[]', flapping_until TIMESTAMPTZ,
  PRIMARY KEY (channel_id, dedupe_key));
CREATE TABLE p_notifications.digest_items (channel_id TEXT NOT NULL, notice_id TEXT NOT NULL, due_at TIMESTAMPTZ
  NOT NULL, PRIMARY KEY (channel_id, notice_id));
CREATE INDEX ON p_notifications.digest_items (due_at);
CREATE TABLE p_notifications.webpush_subscriptions (id TEXT PRIMARY KEY, account_id TEXT NOT NULL,
  endpoint TEXT NOT NULL UNIQUE, keys_sealed TEXT NOT NULL, device_label TEXT, min_severity TEXT NOT NULL
  DEFAULT 'critical', created_at TIMESTAMPTZ NOT NULL DEFAULT now(), last_ok_at TIMESTAMPTZ);
CREATE TABLE p_notifications.vapid (id TEXT PRIMARY KEY, public_key TEXT NOT NULL, private_sealed TEXT NOT NULL,
  active BOOLEAN NOT NULL);
```

Retention: `notices` and `deliveries` 30 days (schedule `notifications.prune`, beside the existing 90-day item prune).

## 2. Contracts

- `crates/contracts/notify`: types per spec decision 1; `render::{markdown_to_slack_mrkdwn, to_html, to_plain,
  truncate}` shared helpers; `conformance` module (render goldens, send against a fixture server, error mapping,
  rate-limit behaviour) that every provider crate runs in its tests.
- `crates/contracts/mail`: `Message { …, via: Option<TransportOverride>, headers: Option<BTreeMap<String,String>> }`
  with `serde(default)`; the sealed job format is unchanged for messages without them (golden test).

## 3. Router (the `notifications` consumer)

1. Durable consumer reads every outbox event whose type is declared in `NotifyEvents` (plus `notify.requested`).
2. Render `Notice` from the `EventSpec` templates (Handlebars-free: a tiny `{field}` interpolation over allow-listed
   fields only; unknown placeholders are a boot-time error).
3. Resolve rules: workspace rules whose scope and match fit → channels; for `in_app`/`email` people channels expand to
   accounts via `TenancyAuthorizer` (read access to the subject), then apply each person's preferences and mutes.
4. Noise: `throttle` row per (channel, `dedupe_key`) under `FOR UPDATE`: suppress repeats, mark flapping, attach to an
   open group (60 s window: the first delivery waits 60 s for siblings when `group_key` already has a pending one).
5. Quiet hours / digest: held deliveries become `digest_items` with `due_at`.
6. Write `notices`, `items` (in-app), `deliveries`, jobs in the consumer's transaction.

## 4. Jobs and programs

| Job / program | What |
|---|---|
| job `notify.deliver` | load delivery + channel (unseal) → provider `render` + `send` with key `<delivery id>` → record result; retry schedule per spec decision 18; `Unauthorized/Gone` → channel `failing` |
| program `notifications.digest` (one per (owner, channel) with pending items; exclusivity `digest:<channel>`) | `Wait until due_at` → `collect` (≤ 40 + count) → `render_digest` → `send` → `done` |
| schedule `notifications.channels.check` (hourly) | channels `failing` for 5 days → `disabled` + `notifications.channel_disabled` outbox event |
| schedule `notifications.prune` (6-hourly) | notices/deliveries > 30 days, confirmed-address tokens > 7 days |

## 5. Providers (crates)

- `notify-chat`: one module per kind (`slack`, `mattermost`, `rocketchat`, `discord`, `teams`, `googlechat`, `lark`,
  `zulip`, `matrix`, `telegram`); all HTTP through `ever_one_outbound::public`; registers kinds into `NotifyChannels`.
- `notify-push`: `ntfy`, `gotify`, `pushover`, `apprise`, `webpush` (VAPID JWT ES256 with `p256::ecdsa`; RFC 8291
  encryption with `p256` ECDH + `hkdf` + `aes-gcm`; no `ece` crate).
- `notify-paging`: Events API v2 (`trigger`, `acknowledge`, `resolve`).
- `notify-fake`: in-memory capture, fault profiles, used by every e2e test.
- `webhooks`: registers kind `webhook`; deliveries reuse `p_webhooks.messages/deliveries` with `source_id = notice id`.
- `notifications`: kinds `in_app`, `email` (templates per category; `MailPreviews` entries per family for staff preview).

## 6. Frontend

`packages/plugins/notifications`: Team → Notifications (channel list with state and last delivery, add-channel dialog
rendered from each kind's `config_schema`, test button; rules editor with scope pickers and a "who would receive this"
preview; delivery log with replay); Account → Notifications (per-category matrix, project mutes, quiet hours, digest
time, devices with "enable push on this device" (service worker from H25), personal channels); the inbox.

## 7. Tests

Unit: templates and allow-lists, rule matching, throttle/group/flap state machine (fake clock), quiet hours across DST,
RFC 8291 vectors. Integration (real Postgres): routing matrix, replay idempotency, kill-mid-delivery, sealing scans,
channel disable. Provider conformance against local fixture servers per kind. e2e: the scenario 1 alert with H16 and
`notify-fake`; inbox + email via the `mail` capture transport. Load: 10,000 notices/min on the seeded corpus.

## 8. Phases

1. Contract, router, rules, preferences, `in_app` + `email` + `webhook` + `fake`, default rules (A-H17-1, 3, 4, 6).
2. `notify-chat` providers (A-H17-2, 5).
3. Delivery robustness: retries, rate limits, log, disable, fallback (A-H17-9, 10, 14).
4. Noise control, digests, quiet hours (A-H17-7, 8).
5. `notify-push` (with Web Push) and `notify-paging`; mail overrides (A-H17-12, 13).
6. Console, CLI, MCP, docs (`docs/platform/notifications.md`) (A-H17-11, 15).
