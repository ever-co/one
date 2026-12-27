-- The App document of each push (spec 089 / H68 decision 6): one row per resource, ref, commit
-- and path, with what was found. The last row without errors is in force, one per resource and
-- ref. `spec_version` 0: the text states no version. The schema (p_app_document) is created by
-- the migrator.
CREATE TABLE IF NOT EXISTS p_app_document.documents (
    resource_id  TEXT        NOT NULL,
    ref          TEXT        NOT NULL,
    commit_sha   TEXT        NOT NULL,
    path         TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    hash         TEXT        NOT NULL,
    spec_version INT         NOT NULL,
    state        TEXT        NOT NULL
                 CHECK (state IN ('in_force', 'superseded', 'errors', 'ignored')),
    issues       JSONB       NOT NULL DEFAULT '[]',
    read_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (resource_id, ref, commit_sha, path)
);

CREATE UNIQUE INDEX IF NOT EXISTS documents_in_force
    ON p_app_document.documents (resource_id, ref) WHERE state = 'in_force';

-- The newest rows of a resource first: what is kept (decision 60, 200 per app) and shown.
CREATE INDEX IF NOT EXISTS documents_newest
    ON p_app_document.documents (resource_id, read_at DESC);
