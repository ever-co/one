-- Spec 082 / H61: a number per workspace that moves in the transaction of every change that
-- sends `variables.changed` or `bindings.changed` for it, so a process that built a redactor from
-- the workspace's own secret values knows, by reading one row, whether that redactor still holds.
-- No row: the workspace has never changed (generation 0). Holds no value and no name.
CREATE TABLE IF NOT EXISTS p_secrets.generations (
    workspace_id TEXT PRIMARY KEY,
    generation BIGINT NOT NULL DEFAULT 0
);
