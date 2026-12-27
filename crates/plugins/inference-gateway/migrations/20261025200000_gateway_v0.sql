-- Spec 017: the inference gateway v0 — IG §5's tables, caller-scoped. No prompt or
-- response body is stored anywhere; tokens are stored as SHA-256 only.

-- `llm_instances`: registrations (IG §3.2). The tenancy columns are copied to usage rows at write
-- time, so usage stays attributable after deregistration.
CREATE TABLE p_inference_gateway.instances (
    instance_id                 TEXT        PRIMARY KEY CHECK (char_length(instance_id) BETWEEN 1 AND 64),
    caller                      TEXT        NOT NULL,
    tenant_id                   TEXT        NOT NULL,
    client_id                   TEXT        NOT NULL,
    group_id                    TEXT,
    labels                      JSONB       NOT NULL DEFAULT '{}',
    managed                     BOOLEAN     NOT NULL,
    runtime                     TEXT        NOT NULL,
    cost_centre                 TEXT        NOT NULL,
    models                      JSONB       NOT NULL,
    budget                      JSONB       NOT NULL,
    monthly_cap_usd             NUMERIC(14, 6),
    runtime_providers_callable  TEXT[]      NOT NULL DEFAULT '{}',
    policy_version              BIGINT      NOT NULL,
    registered_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    deregistered_at             TIMESTAMPTZ,
    FOREIGN KEY (caller, tenant_id) REFERENCES p_inference_gateway.tenants (caller, tenant_id)
);
CREATE INDEX instances_tenant ON p_inference_gateway.instances (caller, tenant_id);

-- `llm_tokens`: hashes only (decision 10).
CREATE TABLE p_inference_gateway.tokens (
    token_hash  TEXT        PRIMARY KEY,
    instance_id TEXT        NOT NULL REFERENCES p_inference_gateway.instances (instance_id),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ NOT NULL,
    revoked_at  TIMESTAMPTZ
);
CREATE INDEX tokens_instance ON p_inference_gateway.tokens (instance_id, created_at DESC);

-- The latest activity transition per instance (decision 13).
CREATE TABLE p_inference_gateway.activity (
    instance_id TEXT        PRIMARY KEY REFERENCES p_inference_gateway.instances (instance_id),
    state       TEXT        NOT NULL,
    at          TIMESTAMPTZ NOT NULL,
    hour_bucket TEXT        NOT NULL
);

-- `llm_budgets`: one row per instance and working hour.
CREATE TABLE p_inference_gateway.budgets (
    instance_id    TEXT          NOT NULL,
    hour_bucket    TEXT          NOT NULL,
    cost_usd       NUMERIC(14, 6) NOT NULL DEFAULT 0,
    limit_usd      NUMERIC(14, 6),
    override       JSONB,
    soft_sent_at   TIMESTAMPTZ,
    hard_sent_at   TIMESTAMPTZ,
    created_at     TIMESTAMPTZ   NOT NULL DEFAULT now(),
    PRIMARY KEY (instance_id, hour_bucket)
);

-- `llm_caps`: spend counters per scope and period (decision 17); limits come from the layers.
CREATE TABLE p_inference_gateway.caps (
    caller       TEXT           NOT NULL,
    scope        TEXT           NOT NULL CHECK (scope IN ('global', 'tenant_day', 'tenant_month', 'client_month', 'group_month', 'instance_month')),
    scope_id     TEXT           NOT NULL,
    period       TEXT           NOT NULL,
    used_usd     NUMERIC(14, 6) NOT NULL DEFAULT 0,
    soft_sent_at TIMESTAMPTZ,
    hard_sent_at TIMESTAMPTZ,
    PRIMARY KEY (caller, scope, scope_id, period)
);

-- `llm_kills` (decision 23).
CREATE TABLE p_inference_gateway.kills (
    kill_id    TEXT        PRIMARY KEY,
    caller     TEXT        NOT NULL,
    scope      TEXT        NOT NULL CHECK (scope IN ('instance', 'group', 'client', 'tenant', 'label', 'model_provider')),
    scope_id   TEXT        NOT NULL,
    tenant_id  TEXT,
    reason     TEXT        NOT NULL,
    issued_by  TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    lifted_at  TIMESTAMPTZ
);
CREATE INDEX kills_active ON p_inference_gateway.kills (caller) WHERE lifted_at IS NULL;

-- `llm_prices`: the configured table, kept with its history (decision 5).
CREATE TABLE p_inference_gateway.prices (
    model             TEXT           NOT NULL,
    valid_from        TIMESTAMPTZ    NOT NULL,
    input_per_m       NUMERIC(14, 6) NOT NULL,
    output_per_m      NUMERIC(14, 6) NOT NULL,
    cache_read_per_m  NUMERIC(14, 6) NOT NULL,
    cache_write_per_m NUMERIC(14, 6) NOT NULL,
    price_source      TEXT           NOT NULL,
    PRIMARY KEY (model, valid_from)
);

-- `llm_usage`: one row per model call, metadata only (decision 19).
CREATE TABLE p_inference_gateway.usage (
    id                 BIGSERIAL      PRIMARY KEY,
    instance_id        TEXT           NOT NULL,
    caller             TEXT           NOT NULL,
    tenant_id          TEXT           NOT NULL,
    client_id          TEXT           NOT NULL,
    group_id           TEXT,
    labels             JSONB          NOT NULL DEFAULT '{}',
    managed            BOOLEAN        NOT NULL,
    runtime            TEXT           NOT NULL,
    cost_centre        TEXT           NOT NULL,
    task_id            TEXT,
    run_id             TEXT,
    task_class         TEXT           NOT NULL,
    model_provider     TEXT           NOT NULL,
    model              TEXT           NOT NULL,
    requested_model    TEXT,
    input_tokens       BIGINT         NOT NULL DEFAULT 0,
    output_tokens      BIGINT         NOT NULL DEFAULT 0,
    cache_read_tokens  BIGINT         NOT NULL DEFAULT 0,
    cache_write_tokens BIGINT         NOT NULL DEFAULT 0,
    cost_usd           NUMERIC(14, 6) NOT NULL,
    price_version      TEXT,
    latency_ms         INTEGER,
    status             INTEGER        NOT NULL,
    routed_from        TEXT,
    fallback_hop       SMALLINT       NOT NULL DEFAULT 0,
    hour_bucket        TEXT           NOT NULL,
    created_at         TIMESTAMPTZ    NOT NULL DEFAULT now()
);
CREATE INDEX usage_tenant ON p_inference_gateway.usage (caller, tenant_id, created_at);
CREATE INDEX usage_instance ON p_inference_gateway.usage (instance_id, created_at);

-- `llm_usage_hourly` with the feed's cursor (decision 20): a row that changes gets a new
-- (xid, seq), so it reappears after a reader's cursor; readers take rows below their snapshot's
-- xmin only, so none commits behind a cursor (the provisioner's events rule).
CREATE SEQUENCE p_inference_gateway.usage_hourly_seq;
CREATE TABLE p_inference_gateway.usage_hourly (
    hour_utc           TIMESTAMPTZ    NOT NULL,
    instance_id        TEXT           NOT NULL,
    runtime            TEXT           NOT NULL,
    model              TEXT           NOT NULL,
    task_class         TEXT           NOT NULL,
    caller             TEXT           NOT NULL,
    tenant_id          TEXT           NOT NULL,
    client_id          TEXT           NOT NULL,
    group_id           TEXT,
    labels             JSONB          NOT NULL DEFAULT '{}',
    managed            BOOLEAN        NOT NULL,
    cost_centre        TEXT           NOT NULL,
    model_provider     TEXT           NOT NULL,
    requests           BIGINT         NOT NULL DEFAULT 0,
    fallbacks          BIGINT         NOT NULL DEFAULT 0,
    input_tokens       BIGINT         NOT NULL DEFAULT 0,
    output_tokens      BIGINT         NOT NULL DEFAULT 0,
    cache_read_tokens  BIGINT         NOT NULL DEFAULT 0,
    cache_write_tokens BIGINT         NOT NULL DEFAULT 0,
    cost_usd           NUMERIC(14, 6) NOT NULL DEFAULT 0,
    price_versions     TEXT[]         NOT NULL DEFAULT '{}',
    price_source       TEXT           NOT NULL DEFAULT 'list',
    xid                XID8           NOT NULL DEFAULT pg_current_xact_id(),
    seq                BIGINT         NOT NULL DEFAULT nextval('p_inference_gateway.usage_hourly_seq'),
    PRIMARY KEY (hour_utc, instance_id, runtime, model, task_class)
);
CREATE INDEX usage_hourly_feed ON p_inference_gateway.usage_hourly (caller, tenant_id, xid, seq);
CREATE INDEX usage_hourly_period ON p_inference_gateway.usage_hourly (caller, tenant_id, hour_utc);

-- Events to the caller (IG §3.2), by cursor (`GET /control/v1/events?after=`).
CREATE TABLE p_inference_gateway.events (
    seq         BIGSERIAL   PRIMARY KEY,
    id          TEXT        NOT NULL UNIQUE,
    caller      TEXT        NOT NULL,
    kind        TEXT        NOT NULL,
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    instance_id TEXT,
    tenant_id   TEXT        NOT NULL,
    client_id   TEXT,
    labels      JSONB       NOT NULL DEFAULT '{}',
    data        JSONB       NOT NULL DEFAULT '{}',
    xid         XID8        NOT NULL DEFAULT pg_current_xact_id()
);
CREATE INDEX events_caller ON p_inference_gateway.events (caller, xid, seq);
