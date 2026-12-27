-- Spec 082 / H61: where each secret value a variable no longer holds was, from
-- the moment a set, a rotation or an unset replaced or removed it: the variable, its name, its
-- backend and its version there. Never the value. Whoever hides what a running workflow step may
-- still print reads the values retired since the oldest such run started (through the
-- configuration contract); the daily purge removes rows older than eight days.
CREATE TABLE IF NOT EXISTS p_secrets.retired_values (
    seq           BIGSERIAL   PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    variable_id   TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    backend       TEXT        NOT NULL,
    value_version TEXT,
    retired_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS retired_values_workspace
    ON p_secrets.retired_values (workspace_id, retired_at);
