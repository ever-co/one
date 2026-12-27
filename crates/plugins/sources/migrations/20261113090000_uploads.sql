-- Uploads (spec 029 / H08 decision 26): source archives a person or `ever-one deploy --dir`
-- sends for a resource. The archive as received (`raw_key`) lives in storage until
-- `sources.upload_validate` refuses it or replaces it with the normalised `.tar.zst`
-- (`storage_key`, with its SHA-256). Nothing here is a secret.
CREATE TABLE IF NOT EXISTS p_sources.uploads (
    id             TEXT PRIMARY KEY,           -- upl_<ULID>
    workspace_id   TEXT NOT NULL,
    resource_id    TEXT NOT NULL,
    status         TEXT NOT NULL
        CHECK (status IN ('receiving', 'validating', 'ready', 'refused', 'expired')),
    -- `direct`: through the platform (at most 100 MiB); `presigned`: straight to storage.
    via            TEXT NOT NULL CHECK (via IN ('direct', 'presigned')),
    -- What a presigned upload said it would send (the URL is signed for exactly that).
    declared_bytes BIGINT,
    raw_key        TEXT,
    format         TEXT,
    size_bytes     BIGINT,
    sha256         TEXT,
    entries        BIGINT,
    content_bytes  BIGINT,
    stripped       TEXT,
    storage_key    TEXT,
    refused_reason TEXT,
    created_by     TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    ready_at       TIMESTAMPTZ,
    expires_at     TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS uploads_resource
    ON p_sources.uploads (resource_id, created_at DESC);
CREATE INDEX IF NOT EXISTS uploads_expiry
    ON p_sources.uploads (expires_at) WHERE status <> 'expired';

-- The upload each resource's spec names now (mirrored like the bindings): an upload a resource
-- uses never expires.
CREATE TABLE IF NOT EXISTS p_sources.upload_refs (
    resource_id  TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    upload_id    TEXT NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS upload_refs_upload ON p_sources.upload_refs (upload_id);
