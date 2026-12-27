-- A workspace's own Git host Apps (spec 029 / H08 decision 7): an App registered through the
-- host's manifest flow (GitHub: github.com or a GitHub Enterprise Server). The row is reserved
-- when the flow starts (its id is in the App's webhook address) and completed when the host
-- converts the manifest. The secrets are sealed with the key ring (row-bound AAD, see the plugin's
-- sealed_columns); the rest is shown.
CREATE TABLE IF NOT EXISTS p_sources.apps (
    id                    TEXT        PRIMARY KEY,               -- happ_<ULID>
    workspace_id          TEXT        NOT NULL,
    host                  TEXT        NOT NULL CHECK (host ~ '^[a-z][a-z0-9-]{0,31}$'),
    status                TEXT        NOT NULL CHECK (status IN ('pending', 'ready')),
    web_base              TEXT        NOT NULL,
    api_base              TEXT        NOT NULL,
    organization          TEXT,
    external_id           TEXT,                                   -- the host's App id
    slug                  TEXT,
    name                  TEXT        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 100),
    owner                 TEXT,
    html_url              TEXT,
    client_id             TEXT,
    client_secret_sealed  TEXT,
    webhook_secret_sealed TEXT,
    private_key_sealed    TEXT,
    created_by            TEXT        NOT NULL,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at            TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS apps_external
    ON p_sources.apps (host, web_base, external_id)
    WHERE external_id IS NOT NULL AND deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS apps_workspace
    ON p_sources.apps (workspace_id, created_at) WHERE deleted_at IS NULL;
