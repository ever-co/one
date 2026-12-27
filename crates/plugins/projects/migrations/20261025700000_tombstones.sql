-- A deleted project whose registry entry could not be removed at once: the read-back must not
-- re-create it while the entry is still in Git (cleared when the entry is gone).
CREATE TABLE IF NOT EXISTS p_projects.tombstones (
    workspace_id TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    slug         TEXT        NOT NULL,
    at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, slug)
);
