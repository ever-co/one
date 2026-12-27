-- Connected accounts (spec 081 / H60, plan §3). A connection to an account at a provider, the calls
-- a scan made of it per hour, the servers adopted from it and the projects imported from it. No
-- column holds a credential value, a variable value or a file's content: a credential lives in a
-- secrets backend at `<workspace>/<connection id>/_/<field>`, and only its field names are here.

-- One connected account. `pending` while its credential is being written (a crash leaves the row
-- for `accounts.prune` to remove with its addresses after an hour), then `ok`, `degraded` (a kind
-- it could read is no longer readable), `revoked` (the provider refused the credential) or
-- `disconnected` (kept for history; the credential is erased).
CREATE TABLE IF NOT EXISTS p_accounts.connections (
    id                   TEXT        PRIMARY KEY,               -- acc_<ULID>
    workspace_id         TEXT        NOT NULL,
    provider             TEXT        NOT NULL,                  -- `fake`, `digitalocean`, …
    family               TEXT        NOT NULL CHECK (family IN ('cloud', 'platform', 'dns')),
    name                 TEXT        NOT NULL,
    method               TEXT        NOT NULL
                             CHECK (method IN ('token', 'key_pair', 'service_account', 'oauth')),
    -- The backend that holds the credential, and the names of its fields (never their values).
    credential_backend   TEXT        NOT NULL,
    credential_fields    TEXT[]      NOT NULL DEFAULT '{}',
    -- When the credential's addresses were removed from the backend (after a disconnect).
    credential_erased_at TIMESTAMPTZ,
    -- What `verify` answered: the account at the provider.
    external_id          TEXT        NOT NULL DEFAULT '',
    external_name        TEXT        NOT NULL DEFAULT '',
    kinds_readable       TEXT[]      NOT NULL DEFAULT '{}',
    kinds_missing        TEXT[]      NOT NULL DEFAULT '{}',
    state                TEXT        NOT NULL DEFAULT 'pending'
                             CHECK (state IN ('pending', 'ok', 'degraded', 'revoked', 'disconnected')),
    -- A code and a sentence, never a value the provider was sent.
    last_error           TEXT,
    verified_at          TIMESTAMPTZ,
    scan_period_minutes  INT         NOT NULL DEFAULT 60,
    -- The provider asked to wait (`Retry-After`): no scan before this.
    not_before           TIMESTAMPTZ,
    created_by           TEXT,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    disconnected_by      TEXT,
    disconnected_at      TIMESTAMPTZ
);
-- One live connection per account at a provider in a workspace.
CREATE UNIQUE INDEX IF NOT EXISTS connections_account
    ON p_accounts.connections (workspace_id, provider, external_id)
    WHERE disconnected_at IS NULL AND state <> 'pending';
CREATE INDEX IF NOT EXISTS connections_state ON p_accounts.connections (state, updated_at);
CREATE INDEX IF NOT EXISTS connections_workspace
    ON p_accounts.connections (workspace_id, created_at DESC);

-- Calls made to a provider for one connection, per hour: a scan keeps to half the provider's
-- hourly budget. Kept 48 hours.
CREATE TABLE IF NOT EXISTS p_accounts.budgets (
    connection_id TEXT        NOT NULL,
    hour          TIMESTAMPTZ NOT NULL,
    calls         INT         NOT NULL DEFAULT 0,
    PRIMARY KEY (connection_id, hour)
);

-- A server of an account adopted as a node (spec 081 §5.4).
CREATE TABLE IF NOT EXISTS p_accounts.server_links (
    id            TEXT        PRIMARY KEY,                       -- asl_<ULID>
    workspace_id  TEXT        NOT NULL,
    connection_id TEXT        NOT NULL,
    item_key      TEXT        NOT NULL,                          -- cloud.server:<native id>
    native_id     TEXT        NOT NULL,
    server_id     TEXT,
    target_id     TEXT,
    method        TEXT        NOT NULL CHECK (method IN ('connect', 'ssh')),
    program_id    TEXT,
    state         TEXT        NOT NULL DEFAULT 'waiting_link'
                      CHECK (state IN ('waiting_link', 'bootstrapping', 'joined', 'expired',
                                       'mismatch', 'released')),
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    joined_at     TIMESTAMPTZ,
    released_at   TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS server_links_live
    ON p_accounts.server_links (connection_id, native_id)
    WHERE state NOT IN ('expired', 'released');
CREATE INDEX IF NOT EXISTS server_links_workspace
    ON p_accounts.server_links (workspace_id, created_at DESC);

-- A project imported from an account or a project file (spec 081 §5.5). The
-- plan holds names, never values; a file is hashed, read in memory and dropped.
CREATE TABLE IF NOT EXISTS p_accounts.imports (
    id              TEXT        PRIMARY KEY,                     -- aim_<ULID>
    workspace_id    TEXT        NOT NULL,
    connection_id   TEXT,
    source_kind     TEXT        NOT NULL CHECK (source_kind IN ('account_item', 'project_file')),
    item_key        TEXT,
    file_name       TEXT,
    file_digest     TEXT,
    importer        TEXT        NOT NULL,
    plan            JSONB       NOT NULL DEFAULT '{}',
    plan_hash       TEXT        NOT NULL DEFAULT '',
    state           TEXT        NOT NULL DEFAULT 'planned'
                        CHECK (state IN ('planned', 'applying', 'applied', 'failed', 'discarded')),
    flow_id         TEXT,
    copy_values     BOOLEAN     NOT NULL DEFAULT false,
    idempotency_key TEXT,
    request_hash    TEXT,
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at     TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS imports_workspace ON p_accounts.imports (workspace_id, created_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS imports_idempotency
    ON p_accounts.imports (workspace_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
