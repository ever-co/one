-- Agent releases and their rollout (spec 025 / H04 decision 15).
--
-- servers.agent_channel   the release channel a server's agent follows.
-- servers.agent_pin       a version the agent stays on (null: follow the channel).
-- p_compute.agent_releases a version for an architecture on a channel: the binary's address,
--                          SHA-256 and the release key's signature.
-- p_compute.agent_rollouts a release's rollout in waves: running, halted (with why) or done.
ALTER TABLE p_compute.servers
    ADD COLUMN agent_channel TEXT NOT NULL DEFAULT 'stable'
        CHECK (agent_channel IN ('stable', 'beta', 'edge')),
    ADD COLUMN agent_pin TEXT;

CREATE TABLE p_compute.agent_releases (
    id          TEXT        PRIMARY KEY,
    version     TEXT        NOT NULL,
    channel     TEXT        NOT NULL CHECK (channel IN ('stable', 'beta', 'edge')),
    arch        TEXT        NOT NULL,
    url         TEXT        NOT NULL,
    sha256      TEXT        NOT NULL,
    signature   TEXT        NOT NULL,
    min_from    TEXT,
    created_by  TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (version, channel, arch)
);

CREATE TABLE p_compute.agent_rollouts (
    id             TEXT        PRIMARY KEY,
    release_id     TEXT        NOT NULL REFERENCES p_compute.agent_releases (id),
    status         TEXT        NOT NULL CHECK (status IN ('running', 'halted', 'done')),
    wave           INTEGER     NOT NULL DEFAULT 0,
    nodes          JSONB       NOT NULL DEFAULT '[]'::jsonb,
    halted_reason  TEXT,
    program_id     TEXT,
    started_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
