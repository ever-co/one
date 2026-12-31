-- Seeing a page is separate from consent. Pin the deployment as well as
-- the full rights hash. A repeat on a new release must show the page again.
CREATE TABLE IF NOT EXISTS p_app_studio.rights_seen (
    workspace_id TEXT NOT NULL,
    app_id TEXT NOT NULL,
    rights_hash TEXT NOT NULL CHECK (rights_hash ~ '^sha256:[0-9a-f]{64}$'),
    account_id TEXT NOT NULL,
    at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    session_id TEXT REFERENCES p_app_studio.sessions(id),
    deployment_id TEXT NOT NULL,
    placement_hash TEXT NOT NULL CHECK (placement_hash ~ '^sha256:[0-9a-f]{64}$'),
    package TEXT NOT NULL CHECK (package ~ '^sha256:[0-9a-f]{64}$'),
    PRIMARY KEY (workspace_id, app_id, rights_hash, account_id, deployment_id, placement_hash)
);
