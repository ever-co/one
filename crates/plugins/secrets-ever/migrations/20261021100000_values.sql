-- Secret values, envelope-encrypted: `sealed_key` is the value's own data key sealed with the
-- platform key ring, `sealed_value` the value sealed with that data key. Both are bound to the
-- row's address, so a row moved elsewhere does not open. `scope` is a project id or `_team`.
CREATE TABLE IF NOT EXISTS p_secrets_ever.secret_values (
    workspace_id TEXT NOT NULL,
    scope        TEXT NOT NULL,
    environment  TEXT NOT NULL,
    name         TEXT NOT NULL,
    sealed_key   TEXT NOT NULL,
    sealed_value TEXT NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, scope, environment, name)
);
