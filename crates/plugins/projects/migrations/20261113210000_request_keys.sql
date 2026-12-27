-- Spec 083 / H62: `request_key` on `projects.create`: one key in a workspace answers the
-- first project it made, for 30 days (a retried call, a durable program after a crash). Expand
-- only.
CREATE TABLE IF NOT EXISTS p_projects.request_keys (
    workspace_id TEXT        NOT NULL,
    key          TEXT        NOT NULL CHECK (char_length(key) BETWEEN 1 AND 64),
    object_id    TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, key)
);
