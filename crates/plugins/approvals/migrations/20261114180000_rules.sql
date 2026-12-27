-- Spec 044 / H23 decision 18: one approval rule per protected environment.
CREATE TABLE IF NOT EXISTS p_approvals.rules (
    workspace_id    TEXT        NOT NULL,
    environment_id  TEXT        NOT NULL,
    project_id      TEXT        NOT NULL,
    -- The rule's fields (`rules::Rule`), validated before they are written.
    rule            JSONB       NOT NULL,
    updated_by      TEXT        NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, environment_id)
);
