-- Servers that run a team's work (FR-010): BYO, managed (the installation's cloud account) and
-- cloud (a team's connected cloud). Each runs the runner agent, which authenticates with a server
-- token stored only as its SHA-256 hash.
CREATE TABLE IF NOT EXISTS p_compute.servers (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    kind          TEXT        NOT NULL CHECK (kind IN ('byo', 'managed', 'cloud')),
    provider      TEXT,
    provider_ref  TEXT,
    size          TEXT,
    region        TEXT,
    ipv4          TEXT,
    token_hash    TEXT        NOT NULL UNIQUE,
    -- What the agent says about the machine (version, os, arch, cpus, memory, hostname).
    info          JSONB       NOT NULL DEFAULT '{}',
    last_seen_at  TIMESTAMPTZ,
    -- Serving time has been published up to here (D18).
    metered_until TIMESTAMPTZ,
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at    TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS servers_workspace ON p_compute.servers (workspace_id) WHERE deleted_at IS NULL;

-- Jobs for the runner `byo:<server>`, delivered to the agent by long-poll. The environment is
-- sealed at rest and cleared once delivered.
CREATE TABLE IF NOT EXISTS p_compute.server_jobs (
    id            TEXT        PRIMARY KEY,
    server_id     TEXT        NOT NULL REFERENCES p_compute.servers(id),
    kind          TEXT        NOT NULL,
    env_sealed    TEXT,
    -- queued | running | exited
    state         TEXT        NOT NULL DEFAULT 'queued',
    exit_code     INTEGER,
    end_requested BOOLEAN     NOT NULL DEFAULT false,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at  TIMESTAMPTZ,
    ended_at      TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS server_jobs_open ON p_compute.server_jobs (server_id, state)
    WHERE state <> 'exited';

-- A team's connected clouds (BYO cloud accounts): the token is sealed (ONE_SEAL_KEYS).
CREATE TABLE IF NOT EXISTS p_compute.clouds (
    workspace_id TEXT        NOT NULL,
    provider     TEXT        NOT NULL,
    token_sealed TEXT        NOT NULL,
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, provider)
);
