-- Operations workflows (spec 082 / H61, plan §4). Workflow definitions with every saved version,
-- the trigger rows the trigger consumer and the schedule job read, the hooks of webhook triggers,
-- runs with their steps and logs, the debounce buckets of event triggers, and a workspace's own
-- templates. Documents hold references, never secret values (the validator refuses a literal that
-- looks like one); a hook's secret is sealed.

-- One workflow. `current_version` is the version a new run pins; `saved_by` is the account whose
-- rights its runs act with. Soft-deleted: runs keep pointing at it.
CREATE TABLE IF NOT EXISTS p_flows.workflows (
    id              TEXT        PRIMARY KEY,               -- wfl_<ULID>
    workspace_id    TEXT        NOT NULL,
    -- NULL: the workflow belongs to the whole workspace.
    project_id      TEXT,
    name            TEXT        NOT NULL,
    state           TEXT        NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'paused')),
    paused_reason   TEXT,
    current_version INT         NOT NULL DEFAULT 0,
    saved_by        TEXT        NOT NULL,
    saved_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by      TEXT        NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at      TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS workflows_workspace ON p_flows.workflows (workspace_id, deleted_at);

-- Every saved version, kept while its workflow exists (a run pins one). `document` is the
-- canonical document; `hash` the SHA-256 of its canonical bytes; `kinds` the kinds it uses
-- (`step:<id>`, `trigger:<id>`); `permissions` what its steps need.
CREATE TABLE IF NOT EXISTS p_flows.versions (
    workflow_id TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    version     INT         NOT NULL,
    document    JSONB       NOT NULL,
    hash        TEXT        NOT NULL,
    kinds       TEXT[]      NOT NULL DEFAULT '{}',
    permissions TEXT[]      NOT NULL DEFAULT '{}',
    saved_by    TEXT        NOT NULL,
    saved_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workflow_id, version)
);

-- The current version's triggers, rebuilt on every save: what the trigger consumer matches events
-- against (`event_types`) and what the schedule job fires (`next_fire_at`).
CREATE TABLE IF NOT EXISTS p_flows.triggers (
    workflow_id  TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    idx          INT         NOT NULL,
    workspace_id TEXT        NOT NULL,
    kind         TEXT        NOT NULL,
    event_types  TEXT[]      NOT NULL DEFAULT '{}',
    filter       JSONB       NOT NULL DEFAULT '{}',
    debounce_ms  BIGINT      NOT NULL DEFAULT 0,
    hold_rule    TEXT        CHECK (hold_rule IN ('release', 'drop')),
    cron         TEXT,
    timezone     TEXT,
    next_fire_at TIMESTAMPTZ,
    hook_id      TEXT,
    PRIMARY KEY (workflow_id, idx)
);
CREATE INDEX IF NOT EXISTS triggers_kind ON p_flows.triggers (kind);
CREATE INDEX IF NOT EXISTS triggers_event_types ON p_flows.triggers USING GIN (event_types);
CREATE INDEX IF NOT EXISTS triggers_due ON p_flows.triggers (next_fire_at) WHERE cron IS NOT NULL;

-- The signed address of a webhook trigger. The secret is shown once (on the save that created it,
-- or on a rotation) and kept sealed (AAD `flows:hook:{id}`).
CREATE TABLE IF NOT EXISTS p_flows.hooks (
    id            TEXT        PRIMARY KEY,               -- wfh_<ULID>
    workflow_id   TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    trigger_idx   INT         NOT NULL,
    workspace_id  TEXT        NOT NULL,
    secret_sealed TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    rotated_at    TIMESTAMPTZ,
    UNIQUE (workflow_id, trigger_idx)
);

-- One run of one pinned version. `trigger` holds names and ids only (never content); `handled`
-- says every failure had an edge (plan D3).
CREATE TABLE IF NOT EXISTS p_flows.runs (
    id           TEXT        PRIMARY KEY,               -- wfr_<ULID>
    workspace_id TEXT        NOT NULL,
    workflow_id  TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    version      INT         NOT NULL,
    trigger      JSONB       NOT NULL DEFAULT '{}',
    inputs       JSONB       NOT NULL DEFAULT '{}',
    status       TEXT        NOT NULL DEFAULT 'queued'
                     CHECK (status IN ('queued', 'running', 'waiting', 'succeeded', 'failed',
                                       'canceled', 'skipped', 'refused')),
    handled      BOOLEAN     NOT NULL DEFAULT false,
    reason       TEXT,
    dedupe_key   TEXT,
    program_id   TEXT,
    started_by   TEXT,
    parent_run   TEXT,
    replay_of    TEXT,
    replay_from  TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at   TIMESTAMPTZ,
    finished_at  TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS runs_workflow ON p_flows.runs (workflow_id, created_at DESC);
CREATE INDEX IF NOT EXISTS runs_workspace ON p_flows.runs (workspace_id, status);
CREATE UNIQUE INDEX IF NOT EXISTS runs_dedupe
    ON p_flows.runs (workflow_id, dedupe_key) WHERE dedupe_key IS NOT NULL;

-- One attempt of one step of a run. `key` is the idempotency key (`wfr_…:<step>:<attempt>`);
-- `outputs` the declared outputs (at most 16 KiB).
CREATE TABLE IF NOT EXISTS p_flows.run_steps (
    run_id      TEXT        NOT NULL REFERENCES p_flows.runs (id),
    step        TEXT        NOT NULL,
    attempt     INT         NOT NULL,
    status      TEXT        NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'running', 'waiting', 'succeeded', 'failed',
                                      'skipped', 'canceled')),
    key         TEXT        NOT NULL,
    handle      JSONB,
    outputs     JSONB,
    error       TEXT,
    log_bytes   INT         NOT NULL DEFAULT 0,
    started_at  TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    PRIMARY KEY (run_id, step, attempt)
);

-- A step attempt's log lines, redacted before they are stored, at most 256 KiB per attempt.
CREATE TABLE IF NOT EXISTS p_flows.run_logs (
    run_id  TEXT        NOT NULL REFERENCES p_flows.runs (id),
    step    TEXT        NOT NULL,
    attempt INT         NOT NULL,
    seq     BIGINT      NOT NULL,
    at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    line    TEXT        NOT NULL,
    PRIMARY KEY (run_id, step, attempt, seq)
);

-- The events of one event trigger gathered within its debounce window (one run per bucket).
CREATE TABLE IF NOT EXISTS p_flows.buckets (
    id          TEXT        PRIMARY KEY,               -- wfb_<ULID>
    workflow_id TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    trigger_idx INT         NOT NULL,
    bucket_key  TEXT        NOT NULL,
    first_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    fire_at     TIMESTAMPTZ NOT NULL,
    held_until  TIMESTAMPTZ,
    last_event  TEXT,
    fields      JSONB       NOT NULL DEFAULT '{}',
    events      INT         NOT NULL DEFAULT 1,
    state       TEXT        NOT NULL DEFAULT 'open'
                    CHECK (state IN ('open', 'held', 'fired', 'dropped')),
    program_id  TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS buckets_open
    ON p_flows.buckets (workflow_id, trigger_idx, bucket_key) WHERE state IN ('open', 'held');

-- A workspace's own templates (plugins' templates come from the FlowTemplates slot).
CREATE TABLE IF NOT EXISTS p_flows.templates (
    id           TEXT        PRIMARY KEY,               -- wft_<ULID>
    workspace_id TEXT        NOT NULL,
    name         TEXT        NOT NULL,
    audience     TEXT[]      NOT NULL DEFAULT '{}',
    document     JSONB       NOT NULL,
    created_by   TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS templates_workspace ON p_flows.templates (workspace_id);
