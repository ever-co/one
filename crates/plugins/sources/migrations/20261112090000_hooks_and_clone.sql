-- Webhooks and clone credentials a workspace connection provisions on a repository (spec 029 /
-- H08 decisions 8, 10, 13 and 21). Both belong to the pair (connection, repository) and are shared
-- by every binding on it; they go when the last binding does.

-- `kind = host`: a webhook installed on the Git host through a connection (GitLab, Gitea,
-- Bitbucket); deliveries arrive at the provider's route `/v1/hooks/<host>/<id>` and are verified
-- with the secret kept here, sealed. `git` and `registry` hooks (generic webhooks, registry
-- webhooks) use the same table when they land.
CREATE TABLE IF NOT EXISTS p_sources.hooks (
    id               TEXT        PRIMARY KEY,                 -- hk_<ULID>
    workspace_id     TEXT        NOT NULL,
    kind             TEXT        NOT NULL DEFAULT 'host' CHECK (kind IN ('host', 'git', 'registry')),
    connection_id    TEXT        REFERENCES p_sources.connections (id),
    resource_id      TEXT,
    host             TEXT,
    repo_owner       TEXT,
    repo_name        TEXT,
    repo_external_id TEXT,
    -- The secret deliveries are verified with, sealed; AAD `sources:hook:{id}` (sealed_columns).
    secret_sealed    TEXT,
    -- For hooks whose sender can only present a token (generic and registry hooks): its SHA-256.
    token_hash       TEXT,
    external_hook_id TEXT,
    url              TEXT,
    state            TEXT        NOT NULL DEFAULT 'pending'
                     CHECK (state IN ('pending', 'installed', 'refused')),
    state_reason     TEXT,
    -- Deliveries that did not verify since `failures_since` (decision 21).
    failures         INT         NOT NULL DEFAULT 0,
    failures_since   TIMESTAMPTZ,
    blocked_until    TIMESTAMPTZ,
    last_delivery_at TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS hooks_host_repo
    ON p_sources.hooks (connection_id, lower(repo_owner), lower(repo_name)) WHERE kind = 'host';
CREATE INDEX IF NOT EXISTS hooks_workspace ON p_sources.hooks (workspace_id);

-- A credential provisioned on the host for clones of one repository: a project deploy token
-- (decision 8) or a deploy key (decision 13). The secret is a sealed credential; AAD
-- `sources:clone:{connection_id}:{repo_key}` (sealed_columns).
CREATE TABLE IF NOT EXISTS p_sources.clone_credentials (
    connection_id TEXT        NOT NULL REFERENCES p_sources.connections (id),
    repo_key      TEXT        NOT NULL,                       -- lower(owner/name)
    kind          TEXT        NOT NULL CHECK (kind IN ('deploy_token', 'deploy_key')),
    secret_sealed TEXT        NOT NULL,
    external_id   TEXT,
    public_key    TEXT,
    expires_at    TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (connection_id, repo_key)
);

-- How a binding learns of new commits: the host's app (`app`), a webhook installed through the
-- connection (`webhook`), polling (`poll`), or not provisioned yet (`pending`). And why its clones
-- are not narrowed to the one repository, when they are not.
ALTER TABLE p_sources.bindings ADD COLUMN IF NOT EXISTS delivery TEXT NOT NULL DEFAULT 'pending';
ALTER TABLE p_sources.bindings DROP CONSTRAINT IF EXISTS bindings_delivery_check;
ALTER TABLE p_sources.bindings ADD CONSTRAINT bindings_delivery_check
    CHECK (delivery IN ('pending', 'app', 'webhook', 'poll'));
ALTER TABLE p_sources.bindings ADD COLUMN IF NOT EXISTS delivery_reason TEXT;
ALTER TABLE p_sources.bindings ADD COLUMN IF NOT EXISTS clone_warning TEXT;
