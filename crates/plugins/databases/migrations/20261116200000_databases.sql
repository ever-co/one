-- Managed databases (spec 035 / H14, plan §1): what the `databases` plugin keeps about each
-- `database` resource beside its envelope in the resource model. Passwords are never here: they
-- live in the workspace's secrets backend (decision 17); these tables hold references only.
-- These tables hold neither the private CA nor people's temporary logins.

CREATE TABLE IF NOT EXISTS p_databases.databases (
    resource_id      TEXT PRIMARY KEY,                -- res_… (kind = 'database')
    workspace_id     TEXT NOT NULL,
    engine           TEXT NOT NULL,
    flavour          TEXT NOT NULL DEFAULT 'standard',
    version_major    TEXT NOT NULL,
    version_full     TEXT,
    image_digest     TEXT,
    mode             TEXT NOT NULL DEFAULT 'dedicated' CHECK (mode IN ('dedicated', 'attach')),
    attach_cluster   TEXT,
    licence_spdx     TEXT NOT NULL,
    licence_class    TEXT NOT NULL,
    tls_mode         TEXT NOT NULL DEFAULT 'public' CHECK (tls_mode IN ('public', 'private')),
    exposure         JSONB,
    pooler           JSONB,
    params           JSONB NOT NULL DEFAULT '{}',
    params_pending   JSONB,
    maintenance      JSONB NOT NULL DEFAULT '{"day":"sun","start":"02:00","hours":2,"auto_minor":true}',
    disk_guard       BOOLEAN NOT NULL DEFAULT true,
    admin_secret_ref TEXT NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS databases_workspace ON p_databases.databases (workspace_id);

CREATE TABLE IF NOT EXISTS p_databases.logical (
    id          TEXT PRIMARY KEY,                     -- dbl_<ulid>
    resource_id TEXT NOT NULL REFERENCES p_databases.databases (resource_id),
    name        TEXT NOT NULL,
    extensions  TEXT[] NOT NULL DEFAULT '{}',
    init_ref    TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at  TIMESTAMPTZ,
    UNIQUE (resource_id, name)
);

CREATE TABLE IF NOT EXISTS p_databases.roles (
    id                   TEXT PRIMARY KEY,            -- dbr_<ulid>
    resource_id          TEXT NOT NULL REFERENCES p_databases.databases (resource_id),
    logical_id           TEXT REFERENCES p_databases.logical (id),
    name                 TEXT NOT NULL,
    kind                 TEXT NOT NULL CHECK (kind IN ('owner', 'app', 'worker', 'ro', 'custom')),
    grants               JSONB,
    conn_limit           INT,
    statement_timeout_ms INT,
    slot_active          CHAR(1) NOT NULL DEFAULT 'a' CHECK (slot_active IN ('a', 'b')),
    secret_ref           TEXT NOT NULL,
    rotation_days        INT,
    rotated_at           TIMESTAMPTZ,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at           TIMESTAMPTZ,
    UNIQUE (resource_id, logical_id, name)
);

-- Decision 9: a workspace's acknowledgement of a service-restricted licence, per SPDX id.
CREATE TABLE IF NOT EXISTS p_databases.licence_acks (
    workspace_id TEXT NOT NULL,
    spdx         TEXT NOT NULL,
    accepted_by  TEXT NOT NULL,
    accepted_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, spdx)
);
