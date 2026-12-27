-- Builds (spec 032 / H11 decisions 4, 19, 24): one row per build, the slots builders run them in,
-- and which builder last built each resource (its cache is warm).

CREATE TABLE IF NOT EXISTS p_builds.builds (
    id                TEXT        PRIMARY KEY,                -- bld_<ulid>
    workspace_id      TEXT        NOT NULL,
    project_id        TEXT        NOT NULL,
    environment_id    TEXT        NOT NULL,
    resource_id       TEXT        NOT NULL,
    ref_key           TEXT        NOT NULL DEFAULT '',
    deployment_id     TEXT,
    program_id        TEXT,
    request_key       TEXT,                                   -- a start with the same key answers this build
    strategy          TEXT        NOT NULL CHECK (strategy IN ('dockerfile', 'detect', 'buildpacks', 'static', 'stack')),
    source            JSONB       NOT NULL,                   -- {kind, commit, ref} (never a credential)
    fingerprint       TEXT        NOT NULL DEFAULT '',
    reused_from       TEXT,
    trust             TEXT        NOT NULL DEFAULT 'trusted' CHECK (trust IN ('trusted', 'untrusted')),
    executor          TEXT,
    builder_target_id TEXT,
    slot              INTEGER,
    handle            TEXT,                                   -- the executor's build id
    platforms         TEXT[]      NOT NULL,
    status            TEXT        NOT NULL CHECK (status IN ('queued', 'running', 'pushing', 'succeeded', 'failed', 'canceled', 'skipped')),
    images            JSONB,
    error             TEXT,
    log_tail          TEXT,
    trigger           TEXT        NOT NULL DEFAULT 'api',
    created_by        TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at        TIMESTAMPTZ,
    ended_at          TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS builds_resource ON p_builds.builds (resource_id, created_at DESC);
CREATE INDEX IF NOT EXISTS builds_workspace ON p_builds.builds (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS builds_open
    ON p_builds.builds (workspace_id, status) WHERE status IN ('queued', 'running', 'pushing');
CREATE UNIQUE INDEX IF NOT EXISTS builds_request_key
    ON p_builds.builds (resource_id, request_key) WHERE request_key IS NOT NULL;

-- A claimed slot of a builder: one build per row; the primary key makes a claim exclusive.
CREATE TABLE IF NOT EXISTS p_builds.slots (
    target_id  TEXT        NOT NULL,
    slot       INTEGER     NOT NULL,
    build_id   TEXT        NOT NULL,
    claimed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (target_id, slot)
);
CREATE UNIQUE INDEX IF NOT EXISTS slots_build ON p_builds.slots (build_id);

-- The builder that last built a resource.
CREATE TABLE IF NOT EXISTS p_builds.affinity (
    resource_id TEXT        PRIMARY KEY,
    target_id   TEXT        NOT NULL,
    at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
