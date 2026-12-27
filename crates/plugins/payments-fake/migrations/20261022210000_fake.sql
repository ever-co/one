-- The fake provider's own state: customers (one per workspace), checkout sessions, usage.
CREATE TABLE IF NOT EXISTS p_payments_fake.customers (
    id                   TEXT        PRIMARY KEY,
    workspace_id         TEXT        NOT NULL UNIQUE,
    subscription_id      TEXT,
    plan                 TEXT        NOT NULL DEFAULT 'hobby',
    -- none | trialing | active | past_due | canceled | paused
    status               TEXT        NOT NULL DEFAULT 'none',
    period_start         TIMESTAMPTZ,
    period_end           TIMESTAMPTZ,
    cancel_at_period_end BOOLEAN     NOT NULL DEFAULT false,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS p_payments_fake.sessions (
    id           TEXT        PRIMARY KEY,
    customer_id  TEXT        NOT NULL REFERENCES p_payments_fake.customers(id),
    -- plan | topup
    kind         TEXT        NOT NULL,
    plan         TEXT,
    amount_minor BIGINT,
    success_url  TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at TIMESTAMPTZ
);
CREATE TABLE IF NOT EXISTS p_payments_fake.usage (
    identifier  TEXT        PRIMARY KEY,
    customer_id TEXT        NOT NULL,
    meter       TEXT        NOT NULL,
    quantity    BIGINT      NOT NULL,
    at          TIMESTAMPTZ NOT NULL
);
