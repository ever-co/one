-- Alerts (spec 037 / H16 decisions 25-28): rules, each (rule, label set)'s state, and
-- silences. `memory` is the state machine's own (its state while flapping, since when a firing
-- alert has been clear, its recent firing/resolved transitions, whether the firing was told).
-- `builtin` names a default rule (one per key and workspace); a default rule is disabled, never
-- deleted.
CREATE TABLE IF NOT EXISTS p_observe.alert_rules (
    id            TEXT PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    scope         JSONB       NOT NULL DEFAULT '{}',
    kind          TEXT        NOT NULL CHECK (kind IN ('metric', 'log', 'absence', 'uptime')),
    expr          JSONB       NOT NULL,
    for_s         INT         NOT NULL DEFAULT 300,
    resolve_for_s INT         NOT NULL DEFAULT 60,
    severity      TEXT        NOT NULL CHECK (severity IN ('info', 'warning', 'critical')),
    labels        JSONB       NOT NULL DEFAULT '{}',
    summary       TEXT        NOT NULL,
    runbook_url   TEXT,
    builtin       TEXT,
    enabled       BOOLEAN     NOT NULL DEFAULT true,
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);

CREATE UNIQUE INDEX IF NOT EXISTS alert_rules_builtin
    ON p_observe.alert_rules (workspace_id, builtin) WHERE builtin IS NOT NULL;

CREATE TABLE IF NOT EXISTS p_observe.alert_states (
    rule_id     TEXT             NOT NULL REFERENCES p_observe.alert_rules (id) ON DELETE CASCADE,
    labels_hash TEXT             NOT NULL,
    labels      JSONB            NOT NULL,
    state       TEXT             NOT NULL,
    since       TIMESTAMPTZ      NOT NULL,
    value       DOUBLE PRECISION,
    memory      JSONB            NOT NULL DEFAULT '{}',
    acked_by    TEXT,
    acked_at    TIMESTAMPTZ,
    updated_at  TIMESTAMPTZ      NOT NULL DEFAULT now(),
    PRIMARY KEY (rule_id, labels_hash)
);

CREATE TABLE IF NOT EXISTS p_observe.silences (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    matchers     JSONB       NOT NULL,
    starts_at    TIMESTAMPTZ NOT NULL,
    ends_at      TIMESTAMPTZ NOT NULL,
    reason       TEXT        NOT NULL,
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS silences_workspace_ends ON p_observe.silences (workspace_id, ends_at);
