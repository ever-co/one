-- Spec 031 / H10: the deployment pipeline. Expand only.
--
-- A pipeline's deployment row (decision 3). `resource_id` and `program_id` came with spec 024's
-- rollouts; a pipeline's row carries a trigger, what the trigger said, its parent (an automatic
-- rollback's original), the build, the steps it went through and why it ended as it did.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS trigger TEXT;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS trigger_detail JSONB;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS parent_id TEXT;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS build_id TEXT;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS phases JSONB NOT NULL DEFAULT '[]';
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS reason TEXT;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS notes JSONB NOT NULL DEFAULT '[]';
-- What makes a request happen once (`DeployOrder::key`): an event delivered twice finds the row
-- its first delivery made (A-H10-13).
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS request_key TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS deployments_request_key
    ON p_deployments.deployments (resource_id, request_key)
    WHERE resource_id IS NOT NULL AND request_key IS NOT NULL;

-- The release each resource runs, and the one before it (decision 4): written in the same
-- transaction as a deployment's terminal status.
CREATE TABLE IF NOT EXISTS p_deployments.release_pointers (
    resource_id         TEXT        PRIMARY KEY,
    workspace_id        TEXT        NOT NULL,
    release_id          TEXT        NOT NULL,
    deployment_id       TEXT        NOT NULL,
    previous_release_id TEXT,
    rolled_back         BOOLEAN     NOT NULL DEFAULT false,
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS release_pointers_workspace
    ON p_deployments.release_pointers (workspace_id);

-- Deploy hooks (decision 7). The token is stored as its SHA-256, the signing secret sealed.
CREATE TABLE IF NOT EXISTS p_deployments.hooks (
    id             TEXT        PRIMARY KEY,
    workspace_id   TEXT        NOT NULL,
    project_id     TEXT        NOT NULL,
    label          TEXT        NOT NULL,
    token_hash     TEXT        NOT NULL UNIQUE,
    secret_sealed  TEXT        NOT NULL,
    selector       JSONB       NOT NULL,
    allowed_params TEXT[]      NOT NULL DEFAULT '{ref,commit,image}',
    created_by     TEXT        NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at   TIMESTAMPTZ,
    revoked_at     TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS hooks_project ON p_deployments.hooks (workspace_id, project_id);

-- Failed hook authentications by caller address (hashed): 10 a minute blocks it for 15 minutes.
CREATE TABLE IF NOT EXISTS p_deployments.hook_failures (
    addr_hash     TEXT        PRIMARY KEY,
    count         INT         NOT NULL,
    since         TIMESTAMPTZ NOT NULL,
    blocked_until TIMESTAMPTZ
);

-- Approvals of a deployment (decision 22): one decision per person.
CREATE TABLE IF NOT EXISTS p_deployments.approvals (
    deployment_id TEXT        NOT NULL,
    account_id    TEXT        NOT NULL,
    decision      TEXT        NOT NULL CHECK (decision IN ('approve', 'reject')),
    comment       TEXT,
    at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (deployment_id, account_id)
);
