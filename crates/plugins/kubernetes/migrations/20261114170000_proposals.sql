-- Proposals (spec 028 / H07 decision 28): each release of a resource on a `gitops` target is a
-- branch, one commit and a change request on the target's repository. A row is written before
-- anything reaches the repository and completed step by step, so an apply cut short resumes under
-- its idempotency key instead of opening a second change request.
CREATE TABLE IF NOT EXISTS p_kubernetes.proposals (
    -- `gop_<ULID>`.
    id              TEXT        PRIMARY KEY,
    target_id       TEXT        NOT NULL,
    workspace_id    TEXT,
    project_id      TEXT        NOT NULL,
    environment_id  TEXT        NOT NULL,
    resource_id     TEXT        NOT NULL,
    -- A per-ref instance; `''` for the environment's own.
    instance        TEXT        NOT NULL DEFAULT '',
    -- The apply's (or destroy's) idempotency key.
    idempotency_key TEXT        NOT NULL,
    -- The workload proposed (canonical JSON; `''` for a removal) and its hash.
    workload        TEXT        NOT NULL,
    release         TEXT        NOT NULL,
    branch          TEXT        NOT NULL,
    commit_sha      TEXT,
    number          BIGINT,
    url             TEXT,
    state           TEXT        NOT NULL
                        CHECK (state IN ('open', 'merged', 'closed', 'superseded', 'no-change')),
    merge_sha       TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS proposals_key
    ON p_kubernetes.proposals (target_id, idempotency_key);
CREATE INDEX IF NOT EXISTS proposals_resource
    ON p_kubernetes.proposals (target_id, resource_id, instance, created_at DESC);
