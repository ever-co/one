-- Spec 013 (D18): builders are billed by the active hour, BYO clouds by the
-- node-hour with a per-cluster minimum.

-- Active builder minutes: one row per team, builder and database-clock minute (R30). The primary
-- key is the dedupe; usage_id names the usage row that billed the minute. Kept for billing only
-- and pruned 90 days after roll-up.
CREATE TABLE IF NOT EXISTS p_billing.builder_minutes (
    workspace_id TEXT        NOT NULL,
    account_id   TEXT        NOT NULL,
    minute       TIMESTAMPTZ NOT NULL,
    rolled_at    TIMESTAMPTZ,
    usage_id     TEXT,
    skipped      TEXT CHECK (skipped IN ('free_plan', 'paused', 'deleted')),
    PRIMARY KEY (workspace_id, account_id, minute),
    CHECK (usage_id IS NULL OR skipped IS NULL)
);
CREATE INDEX IF NOT EXISTS builder_minutes_to_roll
    ON p_billing.builder_minutes (minute) WHERE rolled_at IS NULL;
CREATE INDEX IF NOT EXISTS builder_minutes_rolled
    ON p_billing.builder_minutes (rolled_at) WHERE rolled_at IS NOT NULL;

-- BYO node time and cluster presence from compute, deduplicated by event id (R123).
CREATE TABLE IF NOT EXISTS p_billing.node_minutes (
    id           TEXT        PRIMARY KEY,  -- compute-node:<server>:<until> | cluster:<ws>:<cluster>:<hour>
    workspace_id TEXT        NOT NULL,
    cluster      TEXT        NOT NULL,     -- cloud:<provider>; later k8s:<id>
    server_id    TEXT,
    minutes      BIGINT      NOT NULL CHECK (minutes >= 0),  -- 0 for a presence row
    at           TIMESTAMPTZ NOT NULL,
    state        TEXT        NOT NULL DEFAULT 'pending'
                 CHECK (state IN ('pending', 'settled', 'expired')),
    period_end   TIMESTAMPTZ,              -- the provider period it settled into
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS node_minutes_pending
    ON p_billing.node_minutes (workspace_id, at) WHERE state = 'pending';

-- The control-plane charge accrued per cluster and provider period. Its usage rows always sum to
-- max(round(node-hours x 300 / 730), 1000) cents for the period.
CREATE TABLE IF NOT EXISTS p_billing.control_plane (
    workspace_id  TEXT        NOT NULL,
    cluster       TEXT        NOT NULL,
    period_end    TIMESTAMPTZ NOT NULL,    -- stable across in-period plan splits
    node_minutes  BIGINT      NOT NULL DEFAULT 0 CHECK (node_minutes >= 0),
    accrued_cents BIGINT      NOT NULL DEFAULT 0 CHECK (accrued_cents >= 0),
    first_seen    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, cluster, period_end)
);

-- What priced a closed period, so staff can explain every credit draw.
ALTER TABLE p_billing.periods ADD COLUMN IF NOT EXISTS lines JSONB;
ALTER TABLE p_billing.periods ADD COLUMN IF NOT EXISTS rates JSONB;
