-- Pull requests (spec 029 / H08 decision 22): forwarded per project, with the author's permission
-- asked of the host once per head commit (the cache), and each delivery forwarded once per project.

CREATE TABLE IF NOT EXISTS p_sources.pr_permissions (
    connection_id TEXT        NOT NULL,
    repo_key      TEXT        NOT NULL,   -- the host's repository id, or lower(owner/name)
    head_sha      TEXT        NOT NULL,
    login         TEXT        NOT NULL,
    permission    TEXT        NOT NULL CHECK (permission IN ('admin', 'write', 'read', 'none')),
    checked_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (connection_id, repo_key, head_sha, login)
);

CREATE TABLE IF NOT EXISTS p_sources.pr_deliveries (
    project_id  TEXT        NOT NULL,
    delivery    TEXT        NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, delivery)
);
