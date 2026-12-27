-- Billing: one account per workspace, metered usage, provider deliveries seen, closed periods.
-- Entitlements are derived from these rows every time and never stored (R32).

CREATE TABLE IF NOT EXISTS p_billing.accounts (
    workspace_id          TEXT        PRIMARY KEY,
    -- The payment provider and its customer, once the team has been to a checkout.
    provider              TEXT,
    customer_id           TEXT,
    subscription_id       TEXT,
    plan                  TEXT        NOT NULL DEFAULT 'hobby',
    -- none | trialing | active | past_due | canceled | paused (what the provider last said, R36)
    status                TEXT        NOT NULL DEFAULT 'none',
    period_start          TIMESTAMPTZ NOT NULL,
    period_end            TIMESTAMPTZ NOT NULL,
    cancel_at_period_end  BOOLEAN     NOT NULL DEFAULT false,
    -- The spend cap (R34): default $100; only billing:manage changes it.
    spend_cap_minor       BIGINT      NOT NULL DEFAULT 10000 CHECK (spend_cap_minor >= 0),
    -- The period whose 75 % alert / pause notice has been sent (once per period).
    alerted_period        TIMESTAMPTZ,
    paused_period         TIMESTAMPTZ,
    -- Prepaid credit as the provider records it; NULL when the platform's ledger is the record.
    provider_credit_minor BIGINT,
    synced_at             TIMESTAMPTZ,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS accounts_customer
    ON p_billing.accounts (provider, customer_id) WHERE customer_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS accounts_period_end ON p_billing.accounts (period_end);

-- Usage, recorded once at the source's end; the id is the dedupe key (R33).
CREATE TABLE IF NOT EXISTS p_billing.usage (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    meter        TEXT        NOT NULL,
    quantity     BIGINT      NOT NULL CHECK (quantity >= 0),
    at           TIMESTAMPTZ NOT NULL,
    source       TEXT        NOT NULL,
    detail       TEXT,
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When the provider accepted it (metered billing); NULL until then, or forever on Hobby.
    reported_at  TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS usage_workspace_at ON p_billing.usage (workspace_id, at);
CREATE INDEX IF NOT EXISTS usage_unreported ON p_billing.usage (recorded_at) WHERE reported_at IS NULL;

-- Provider deliveries already acted on (a retried delivery is acknowledged and skipped).
CREATE TABLE IF NOT EXISTS p_billing.provider_events (
    provider    TEXT        NOT NULL,
    id          TEXT        NOT NULL,
    kind        TEXT        NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, id)
);

-- Closed periods: what was spent and how much prepaid credit it drew.
CREATE TABLE IF NOT EXISTS p_billing.periods (
    workspace_id       TEXT        NOT NULL,
    period_start       TIMESTAMPTZ NOT NULL,
    period_end         TIMESTAMPTZ NOT NULL,
    plan               TEXT        NOT NULL,
    spent_minor        BIGINT      NOT NULL,
    credit_drawn_minor BIGINT      NOT NULL DEFAULT 0,
    closed_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, period_start)
);
