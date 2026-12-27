-- Spec 038 / H17 (plan §1): channels, rules, preferences, notices and their deliveries, noise
-- control and digests. The inbox (`items`) is unchanged.

-- A destination: a team's (`workspace_id`) or a person's (`account_id`), never both. Secret fields
-- are sealed in `secret_sealed` (AAD `notify:<id>`); `config` holds the others.
CREATE TABLE IF NOT EXISTS p_notifications.channels (
    id               TEXT        PRIMARY KEY,
    workspace_id     TEXT,
    account_id       TEXT,
    kind             TEXT        NOT NULL,
    name             TEXT        NOT NULL,
    config           JSONB       NOT NULL DEFAULT '{}',
    secret_sealed    TEXT,
    quiet_hours      JSONB,
    state            TEXT        NOT NULL DEFAULT 'active'
                                 CHECK (state IN ('active', 'failing', 'disabled')),
    failing_since    TIMESTAMPTZ,
    disabled_reason  TEXT,
    created_by       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((workspace_id IS NULL) <> (account_id IS NULL))
);
CREATE INDEX IF NOT EXISTS channels_workspace ON p_notifications.channels (workspace_id)
    WHERE workspace_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS channels_account ON p_notifications.channels (account_id)
    WHERE account_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS channels_failing ON p_notifications.channels (failing_since)
    WHERE state = 'failing';

-- Fixed email addresses of a channel: nothing is sent to one until it is confirmed by link.
CREATE TABLE IF NOT EXISTS p_notifications.email_addresses (
    channel_id    TEXT        NOT NULL REFERENCES p_notifications.channels (id) ON DELETE CASCADE,
    address       TEXT        NOT NULL,
    token_hash    TEXT,
    confirmed_at  TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_id, address)
);

-- Which notices go to which channels: a team's or a person's.
CREATE TABLE IF NOT EXISTS p_notifications.rules (
    id                 TEXT        PRIMARY KEY,
    workspace_id       TEXT,
    account_id         TEXT,
    name               TEXT        NOT NULL,
    scope              JSONB       NOT NULL DEFAULT '{}',
    match              JSONB       NOT NULL DEFAULT '{}',
    channel_ids        TEXT[]      NOT NULL DEFAULT '{}',
    delivery           TEXT        NOT NULL DEFAULT 'immediate'
                                   CHECK (delivery IN ('immediate', 'digest', 'both')),
    repeat_interval_s  INT,
    builtin            TEXT,
    enabled            BOOLEAN     NOT NULL DEFAULT true,
    created_by         TEXT,
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((workspace_id IS NULL) <> (account_id IS NULL))
);
CREATE INDEX IF NOT EXISTS rules_workspace ON p_notifications.rules (workspace_id)
    WHERE workspace_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS rules_account ON p_notifications.rules (account_id)
    WHERE account_id IS NOT NULL;
-- One of each default rule per team (decision 15), so creating them again changes nothing.
CREATE UNIQUE INDEX IF NOT EXISTS rules_builtin ON p_notifications.rules (workspace_id, builtin)
    WHERE builtin IS NOT NULL;

-- A person's preferences: they narrow what team rules send to their in-app and email.
CREATE TABLE IF NOT EXISTS p_notifications.preferences (
    account_id      TEXT        PRIMARY KEY,
    per_event       JSONB       NOT NULL DEFAULT '{}',
    muted_projects  TEXT[]      NOT NULL DEFAULT '{}',
    quiet_hours     JSONB,
    digest          JSONB       NOT NULL DEFAULT '{"cadence": "daily", "at": "08:00"}',
    timezone        TEXT        NOT NULL DEFAULT 'UTC',
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- A rendered notice (allow-listed fields only). Its id derives from the outbox event's, so
-- re-processing an event is a no-op.
CREATE TABLE IF NOT EXISTS p_notifications.notices (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    event_type    TEXT        NOT NULL,
    category      TEXT        NOT NULL,
    severity      TEXT        NOT NULL,
    subject       JSONB       NOT NULL,
    body          JSONB       NOT NULL,
    dedupe_key    TEXT        NOT NULL,
    group_key     TEXT        NOT NULL,
    state         TEXT        NOT NULL,
    occurred_at   TIMESTAMPTZ NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS notices_created ON p_notifications.notices (created_at);

-- One delivery per (notice, channel): the delivery log.
CREATE TABLE IF NOT EXISTS p_notifications.deliveries (
    id                 TEXT        PRIMARY KEY,
    notice_id          TEXT        NOT NULL REFERENCES p_notifications.notices (id) ON DELETE CASCADE,
    channel_id         TEXT        NOT NULL REFERENCES p_notifications.channels (id) ON DELETE CASCADE,
    workspace_id       TEXT,
    status             TEXT        NOT NULL DEFAULT 'pending'
                                   CHECK (status IN ('pending', 'sent', 'failed', 'suppressed',
                                                     'grouped', 'held')),
    suppressed_reason  TEXT,
    attempts           INT         NOT NULL DEFAULT 0,
    last_status        INT,
    last_response      TEXT,
    last_error         TEXT,
    latency_ms         INT,
    next_attempt_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (notice_id, channel_id)
);
CREATE INDEX IF NOT EXISTS deliveries_channel ON p_notifications.deliveries (channel_id, created_at DESC);
CREATE INDEX IF NOT EXISTS deliveries_created ON p_notifications.deliveries (created_at);

-- Noise control per (channel, dedupe key): repeats, flapping (decisions 21 to 23).
CREATE TABLE IF NOT EXISTS p_notifications.throttle (
    channel_id      TEXT        NOT NULL,
    dedupe_key      TEXT        NOT NULL,
    last_sent_at    TIMESTAMPTZ NOT NULL,
    suppressed      INT         NOT NULL DEFAULT 0,
    transitions     JSONB       NOT NULL DEFAULT '[]',
    flapping_until  TIMESTAMPTZ,
    PRIMARY KEY (channel_id, dedupe_key)
);

-- Notices held for a digest or the end of quiet hours (decisions 24, 25).
CREATE TABLE IF NOT EXISTS p_notifications.digest_items (
    channel_id  TEXT        NOT NULL,
    notice_id   TEXT        NOT NULL,
    due_at      TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (channel_id, notice_id)
);
CREATE INDEX IF NOT EXISTS digest_items_due ON p_notifications.digest_items (due_at);

-- A person's browsers for Web Push; the keys are sealed.
CREATE TABLE IF NOT EXISTS p_notifications.webpush_subscriptions (
    id            TEXT        PRIMARY KEY,
    account_id    TEXT        NOT NULL,
    endpoint      TEXT        NOT NULL UNIQUE,
    keys_sealed   TEXT        NOT NULL,
    device_label  TEXT,
    min_severity  TEXT        NOT NULL DEFAULT 'critical',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_ok_at    TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS webpush_account ON p_notifications.webpush_subscriptions (account_id);

-- The installation's VAPID key pair for Web Push; the private key is sealed.
CREATE TABLE IF NOT EXISTS p_notifications.vapid (
    id              TEXT        PRIMARY KEY,
    public_key      TEXT        NOT NULL,
    private_sealed  TEXT        NOT NULL,
    active          BOOLEAN     NOT NULL
);
