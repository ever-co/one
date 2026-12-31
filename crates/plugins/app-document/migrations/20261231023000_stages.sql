-- H68. Receipts for target observations, never a source of approval.
-- Identity includes every signed pin and the host's scope. Attempt numbers
-- keep an interrupted scheduler from overwriting a later observation.
CREATE TABLE IF NOT EXISTS p_app_document.stages (
    workspace_id TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    environment TEXT NOT NULL,
    release_id TEXT NOT NULL,
    deployment_id TEXT NOT NULL,
    identity_hash TEXT NOT NULL,
    stage TEXT NOT NULL CHECK (stage IN ('built','checked','planned','approved',
        'created','migrated','uploaded','verified','live')),
    operation_key TEXT NOT NULL,
    attempt BIGINT NOT NULL CHECK (attempt > 0),
    state TEXT NOT NULL CHECK (state IN ('running','waiting','done','failed')),
    observed TEXT,
    detail JSONB NOT NULL DEFAULT '{}',
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at TIMESTAMPTZ,
    PRIMARY KEY (release_id, environment, stage),
    CHECK ((state = 'running') = (ended_at IS NULL)),
    CHECK (state <> 'done' OR observed IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS stages_deployment ON p_app_document.stages
    (workspace_id, deployment_id);
