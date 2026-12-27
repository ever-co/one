-- One-flow Git deploy (spec 083 / H62, plan §2). A flow is one path from "here is a repository" to
-- "it runs at this address": what was detected, the plan the person confirmed, the program that
-- applied it and what it made. No column holds repository content or a variable's value: the
-- detection keeps conclusions (file names, booleans, ports, versions, variable names), and a value
-- given at create time waits sealed in `pending_values` until the step that sets it.

CREATE TABLE IF NOT EXISTS p_deploy_flow.flows (
    id               TEXT        PRIMARY KEY,               -- dfl_<ULID>
    workspace_id     TEXT        NOT NULL,
    created_by       TEXT        NOT NULL,                  -- the account that asked
    principal        JSONB       NOT NULL,                  -- the request's principal (ids only), replayed by the program
    surface          TEXT        NOT NULL DEFAULT 'api'
                     CHECK (surface IN ('console', 'cli', 'api', 'mcp', 'assistant')),
    status           TEXT        NOT NULL
                     CHECK (status IN ('detected', 'planned', 'applying', 'succeeded', 'failed', 'canceled')),
    input            JSONB       NOT NULL,                  -- repository or image, ref, root, target, choices; names, never values
    detection        JSONB,
    findings         JSONB       NOT NULL DEFAULT '[]'::jsonb,
    plan             JSONB,
    plan_hash        TEXT,
    program_id       TEXT,
    result           JSONB,
    diagnosis        JSONB,
    idempotency_key  TEXT,
    request_hash     TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at      TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS flows_workspace_created
    ON p_deploy_flow.flows (workspace_id, created_at DESC, id DESC);
CREATE UNIQUE INDEX IF NOT EXISTS flows_workspace_idempotency
    ON p_deploy_flow.flows (workspace_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS flows_status_updated
    ON p_deploy_flow.flows (status, updated_at);

-- The steps of a flow's create program (spec 083), one per planned operation.
CREATE TABLE IF NOT EXISTS p_deploy_flow.steps (
    flow_id      TEXT        NOT NULL REFERENCES p_deploy_flow.flows (id) ON DELETE CASCADE,
    seq          INTEGER     NOT NULL,
    op           TEXT        NOT NULL,
    subject      TEXT        NOT NULL,
    state        TEXT        NOT NULL
                 CHECK (state IN ('pending', 'running', 'done', 'reused', 'skipped', 'failed', 'undone')),
    object_id    TEXT,
    detail       JSONB       NOT NULL DEFAULT '{}'::jsonb,
    error        TEXT,
    started_at   TIMESTAMPTZ,
    finished_at  TIMESTAMPTZ,
    PRIMARY KEY (flow_id, seq)
);

-- Values given at create time, sealed with the installation's key ring under associated data
-- `deploy-flow:<flow>:<name>`; the step that sets a variable deletes its row in the same
-- transaction (spec 083), and none outlives 24 hours.
CREATE TABLE IF NOT EXISTS p_deploy_flow.pending_values (
    flow_id     TEXT        NOT NULL REFERENCES p_deploy_flow.flows (id) ON DELETE CASCADE,
    name        TEXT        NOT NULL,
    sealed      TEXT        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (flow_id, name)
);
