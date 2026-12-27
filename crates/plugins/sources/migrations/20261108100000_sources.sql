-- Sources (spec 029 / H08): a workspace's connections to Git hosts and the binding index of the
-- resources whose spec names a Git source. The schema (p_sources) is created by the migrator.
-- Resources live in `p_resources`; this schema names them by id only (plugins never join each
-- other's tables). Ids are `<prefix>_<ULID>` (spec 022 decision 7a).

CREATE TABLE IF NOT EXISTS p_sources.connections (
    id                   TEXT        PRIMARY KEY,                 -- con_<ULID>
    workspace_id         TEXT        NOT NULL,
    -- A Git host provider's id (`github`, `gitlab`, `fake`, …): providers are plugins, so the
    -- list is the registry's, not a constraint here.
    host                 TEXT        NOT NULL CHECK (host ~ '^[a-z][a-z0-9-]{0,31}$'),
    kind                 TEXT        NOT NULL
                         CHECK (kind IN ('installation', 'token', 'basic', 'ssh_key', 'oauth_app', 'none')),
    label                TEXT        NOT NULL CHECK (char_length(label) BETWEEN 1 AND 200),
    -- What the connection is unique by on the host: an installation id, a group, an instance.
    external_ref         TEXT,
    login                TEXT,
    base_url             TEXT,
    internal_url         TEXT,
    -- The credential, sealed with the key ring; AAD `sources:connection:{id}` (sealed_columns).
    credential_sealed    TEXT,
    host_key_fingerprint TEXT,
    host_key_pinned_at   TIMESTAMPTZ,
    status               TEXT        NOT NULL DEFAULT 'ok'
                         CHECK (status IN ('ok', 'needs_reconnect', 'host_key_changed', 'revoked')),
    created_by           TEXT        NOT NULL,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at           TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS connections_ref
    ON p_sources.connections (workspace_id, host, external_ref)
    WHERE deleted_at IS NULL AND external_ref IS NOT NULL;
CREATE INDEX IF NOT EXISTS connections_workspace
    ON p_sources.connections (workspace_id, created_at) WHERE deleted_at IS NULL;

-- One row per resource whose spec's `source` is a Git repository (decision 5): an index mirrored
-- from the resource model by the `sources.bindings_mirror` consumer, never written by a route.
CREATE TABLE IF NOT EXISTS p_sources.bindings (
    resource_id      TEXT        PRIMARY KEY,                     -- res_<ULID>
    workspace_id     TEXT        NOT NULL,
    project_id       TEXT        NOT NULL,
    environment_id   TEXT        NOT NULL,
    ref_key          TEXT        NOT NULL DEFAULT '',             -- spec H12's per-ref instances
    connection_id    TEXT        NOT NULL REFERENCES p_sources.connections (id),
    host             TEXT        NOT NULL,
    repo_owner       TEXT        NOT NULL,
    repo_name        TEXT        NOT NULL,
    -- The host's stable repository id: a rename or transfer keeps the binding.
    repo_external_id TEXT,
    ref_kind         TEXT        NOT NULL CHECK (ref_kind IN ('branch', 'tag', 'commit')),
    ref_value        TEXT        NOT NULL,
    root_dir         TEXT        NOT NULL DEFAULT '',
    watch_paths      TEXT[]      NOT NULL DEFAULT '{}',
    skip_markers     BOOLEAN     NOT NULL DEFAULT true,
    auto             TEXT        NOT NULL DEFAULT 'push' CHECK (auto IN ('push', 'tag', 'off')),
    -- The last commit routing saw for the bound ref (a redelivery of it changes nothing).
    last_seen_sha    TEXT,
    last_event_at    TIMESTAMPTZ,
    poll_interval_s  INT         CHECK (poll_interval_s BETWEEN 60 AND 3600),
    next_poll_at     TIMESTAMPTZ,
    health           TEXT        NOT NULL DEFAULT 'ok'
                     CHECK (health IN ('ok', 'webhook_failing', 'unavailable', 'paused')),
    health_reason    TEXT,
    -- The resource spec's generation this row mirrors (an older read never overwrites a newer).
    generation       BIGINT      NOT NULL,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS bindings_repo ON p_sources.bindings (host, repo_external_id);
CREATE INDEX IF NOT EXISTS bindings_repo_name
    ON p_sources.bindings (host, lower(repo_owner), lower(repo_name));
CREATE INDEX IF NOT EXISTS bindings_connection ON p_sources.bindings (connection_id);
CREATE INDEX IF NOT EXISTS bindings_poll
    ON p_sources.bindings (next_poll_at) WHERE next_poll_at IS NOT NULL;
