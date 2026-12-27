-- Enrolment tokens (spec 025 / H04): a workspace's token that enrols new
-- nodes, each a `byo` server carrying the token's labels (with those its group's selector
-- requires) and its agent policy level. Every use a live token still has counts against the
-- workspace's `servers` limit until the token expires or is revoked.
CREATE TABLE p_compute.enrolment_tokens (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    token_hash    TEXT        NOT NULL UNIQUE,
    labels        JSONB       NOT NULL DEFAULT '{}'::jsonb,
    group_name    TEXT,
    policy        JSONB       NOT NULL DEFAULT '{}'::jsonb,
    uses          INTEGER     NOT NULL CHECK (uses BETWEEN 1 AND 100),
    used          INTEGER     NOT NULL DEFAULT 0,
    expires_at    TIMESTAMPTZ NOT NULL,
    revoked_at    TIMESTAMPTZ,
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX enrolment_tokens_live ON p_compute.enrolment_tokens (workspace_id)
    WHERE revoked_at IS NULL;
