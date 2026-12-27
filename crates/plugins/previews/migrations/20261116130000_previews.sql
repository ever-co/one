-- Preview environments (spec 033 / H12, plan §1): settings per project, preview groups per ref,
-- and the instances each group made from its template resources. Projects, resources and
-- environments are named by id only (plugins never join each other's tables).

-- Every key of spec §3, validated before it is written (`settings::Settings`); a project without
-- a row has the defaults.
CREATE TABLE IF NOT EXISTS p_previews.settings (
    project_id   TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    settings     JSONB       NOT NULL,
    updated_by   TEXT,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- One preview group per project and ref (decision 3).
CREATE TABLE IF NOT EXISTS p_previews.previews (
    id                 TEXT        PRIMARY KEY,                  -- prv_<ULID>
    workspace_id       TEXT        NOT NULL,
    project_id         TEXT        NOT NULL,
    ref_key            TEXT        NOT NULL,                     -- `PreviewRef::key`: pr:42, branch:x
    origin             TEXT        NOT NULL CHECK (origin IN ('pr', 'branch', 'manual')),
    -- The pull request it follows, when it does: host (github|gitlab|bitbucket|gitea), repo, number.
    host               TEXT,
    repo               TEXT,
    number             INT,
    head_sha           TEXT,
    head_ref           TEXT,
    trust              TEXT        NOT NULL CHECK (trust IN ('trusted', 'untrusted')),
    approved_sha       TEXT,
    approved_by        TEXT,
    status             TEXT        NOT NULL CHECK (status IN ('pending_approval', 'creating', 'ready',
                                       'failed', 'limited', 'sleeping', 'destroying', 'destroyed')),
    -- The pull-request comment it edits (decision 20) and what it last said.
    comment_ref        TEXT,
    comment_hash       TEXT,
    comment_updated_at TIMESTAMPTZ,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_deployed_at   TIMESTAMPTZ,
    expires_at         TIMESTAMPTZ NOT NULL,
    destroyed_at       TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS previews_live
    ON p_previews.previews (project_id, ref_key) WHERE status <> 'destroyed';
CREATE INDEX IF NOT EXISTS previews_expiry
    ON p_previews.previews (expires_at) WHERE status NOT IN ('destroying', 'destroyed');
CREATE INDEX IF NOT EXISTS previews_workspace
    ON p_previews.previews (workspace_id, project_id, created_at DESC);

-- What a group made of each template resource; `instance_resource_id` is the per-ref instance
-- (`res_…`) once it exists, `database_mode` a database member's mode (decision 15).
CREATE TABLE IF NOT EXISTS p_previews.members (
    preview_id           TEXT NOT NULL REFERENCES p_previews.previews (id) ON DELETE CASCADE,
    template_resource_id TEXT NOT NULL,
    instance_resource_id TEXT,
    database_mode        TEXT CHECK (database_mode IN ('database', 'instance', 'copy', 'fork', 'shared')),
    PRIMARY KEY (preview_id, template_resource_id)
);
