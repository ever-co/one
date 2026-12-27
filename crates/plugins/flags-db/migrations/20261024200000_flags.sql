-- Feature flags: a master switch, allow-lists and a percentage rollout (spec 005).
CREATE TABLE IF NOT EXISTS p_flags.flags (
    key         TEXT        PRIMARY KEY CHECK (key ~ '^[a-z0-9_.-]{1,64}$'),
    description TEXT        NOT NULL DEFAULT '',
    enabled     BOOLEAN     NOT NULL DEFAULT false,
    rollout     INTEGER     NOT NULL DEFAULT 0 CHECK (rollout BETWEEN 0 AND 100),
    accounts    TEXT[]      NOT NULL DEFAULT '{}',
    workspaces  TEXT[]      NOT NULL DEFAULT '{}',
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
