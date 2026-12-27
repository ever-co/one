-- The resource model (spec 022 / H01): environments as rows, the resource envelope, and the archive
-- of purged definitions. Ids are `<prefix>_<ULID>` (decision 7a). Projects live in `p_projects`;
-- this schema names them by id only (plugins never join each other's tables).

CREATE TABLE IF NOT EXISTS p_resources.environments (
    id                TEXT        PRIMARY KEY,               -- env_<ULID>
    workspace_id      TEXT        NOT NULL,
    project_id        TEXT        NOT NULL,
    name              TEXT        NOT NULL,
    kind              TEXT        NOT NULL CHECK (kind IN ('production', 'preview', 'development', 'custom')),
    protected         BOOLEAN     NOT NULL DEFAULT false,
    default_placement JSONB,
    labels            JSONB       NOT NULL DEFAULT '{}',     -- decision 26
    -- `ever.yml` (Zero projects, Git-first) or `platform` (built-ins, app projects).
    source            TEXT        NOT NULL DEFAULT 'platform' CHECK (source IN ('platform', 'ever.yml')),
    created_by        TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS environments_name
    ON p_resources.environments (project_id, name) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS environments_workspace
    ON p_resources.environments (workspace_id, project_id) WHERE deleted_at IS NULL;

CREATE TABLE IF NOT EXISTS p_resources.resources (
    id                  TEXT        PRIMARY KEY,             -- res_<ULID>
    workspace_id        TEXT        NOT NULL,
    project_id          TEXT        NOT NULL,
    environment_id      TEXT        NOT NULL REFERENCES p_resources.environments(id),
    kind                TEXT        NOT NULL,
    name                TEXT        NOT NULL,
    spec                JSONB       NOT NULL,
    spec_version        INT         NOT NULL DEFAULT 1,
    placement           JSONB,
    -- Written only by programs, from target reports (decision 10).
    status              JSONB       NOT NULL DEFAULT '{"phase":"pending-target"}',
    generation          BIGINT      NOT NULL DEFAULT 1,
    observed_generation BIGINT      NOT NULL DEFAULT 0,
    labels              JSONB       NOT NULL DEFAULT '{}',   -- decision 26
    prevent_destroy     BOOLEAN     NOT NULL DEFAULT false,  -- decision 30
    created_by          TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at          TIMESTAMPTZ,
    purge_after         TIMESTAMPTZ,
    -- A destroy without an export was confirmed (who, when), recorded for the audit (decision 11).
    destroy_confirmed   JSONB
);
CREATE UNIQUE INDEX IF NOT EXISTS resources_name
    ON p_resources.resources (environment_id, name) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS resources_project
    ON p_resources.resources (project_id, environment_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS resources_workspace
    ON p_resources.resources (workspace_id, id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS resources_labels
    ON p_resources.resources USING gin (labels jsonb_path_ops) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS resources_purge
    ON p_resources.resources (purge_after) WHERE deleted_at IS NOT NULL;

-- A purged resource's definition (and its releases), kept 90 days (decision 11a, Q-H01-8). No
-- secret value (releases hold references) and no data (exports are decision 11's job).
CREATE TABLE IF NOT EXISTS p_resources.archive (
    subject_id   TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    kind         TEXT        NOT NULL,
    snapshot     JSONB       NOT NULL,
    purged_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS archive_purged ON p_resources.archive (purged_at);
