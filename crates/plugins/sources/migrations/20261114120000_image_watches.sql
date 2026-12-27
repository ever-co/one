-- Image watches (spec 029 / H08 decisions 23-24): one row per resource whose spec's `source` is
-- an image tracked by a tag, a semver range or a pattern, mirrored from the resource model by the
-- `sources.bindings_mirror` consumer. `sources.image_poll` resolves due rows through the
-- workspace's registry and appends `source.image_updated` once per new digest. A registry that
-- can only call a plain URL calls `/v1/hooks/registry/<token>`: the token is stored as its SHA-256
-- (a call only makes the watch due; the registry stays the source of truth).
CREATE TABLE IF NOT EXISTS p_sources.image_watches (
    resource_id        TEXT        PRIMARY KEY,                  -- res_<ULID>
    workspace_id       TEXT        NOT NULL,
    registry_id        TEXT        NOT NULL,                     -- reg_<ULID> (spec H11)
    repository         TEXT        NOT NULL,
    mode               TEXT        NOT NULL CHECK (mode IN ('tag', 'semver', 'regex')),
    value              TEXT        NOT NULL,
    interval_minutes   INTEGER     NOT NULL DEFAULT 5 CHECK (interval_minutes BETWEEN 1 AND 60),
    last_tag           TEXT,
    last_digest        TEXT,
    last_error         TEXT,
    hook_token_sha256  TEXT,
    next_poll_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS image_watches_due ON p_sources.image_watches (next_poll_at);
CREATE UNIQUE INDEX IF NOT EXISTS image_watches_hook
    ON p_sources.image_watches (hook_token_sha256) WHERE hook_token_sha256 IS NOT NULL;
