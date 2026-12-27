-- Apps registered through the API (spec 021). The schema (p_apps) is created by the migrator.
-- The manifest is stored as submitted, after the schema and the cross-checks passed; it is
-- checked again on every read, so a row an older schema accepted is never served unchecked.
CREATE TABLE IF NOT EXISTS p_apps.apps (
    id            TEXT        PRIMARY KEY CHECK (id ~ '^[a-z][a-z0-9-]*[a-z0-9]$' AND char_length(id) BETWEEN 2 AND 30),
    manifest      JSONB       NOT NULL,
    registered_by TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
