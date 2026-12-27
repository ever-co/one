-- Secret versions (spec 030 / H09 decision 20): every write of a value gets the next version, and
-- the previous ones are kept (the last 10, for 30 days) so a release can pin `(address, version)`
-- and a rollback restores it. Same envelope as `secret_values`; the AAD also binds the version
-- (`secrets-ever:{workspace_id}/{scope}/{environment}/{name}@{version}`). Expand only.

ALTER TABLE p_secrets_ever.secret_values ADD COLUMN IF NOT EXISTS version BIGINT NOT NULL DEFAULT 1;

CREATE TABLE IF NOT EXISTS p_secrets_ever.secret_versions (
    workspace_id TEXT        NOT NULL,
    scope        TEXT        NOT NULL,
    environment  TEXT        NOT NULL,
    name         TEXT        NOT NULL,
    version      BIGINT      NOT NULL,
    sealed_key   TEXT        NOT NULL,
    sealed_value TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, scope, environment, name, version)
);
CREATE INDEX IF NOT EXISTS secret_versions_age ON p_secrets_ever.secret_versions (created_at);
