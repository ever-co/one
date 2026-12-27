-- Commands across replicas (spec 025 / H04 decision 12a, plan §4a).
--
-- p_compute.replicas       every replica of Ever One that holds links beats here every 10 s;
--                          one silent for 30 s is gone.
-- p_compute.links          which replica holds a server's link, with the link's facts.
-- p_compute.node_commands  a command issued in one replica for a link another holds, one row
--                          per server and idempotency key; the holder writes the answer.
--                          Payloads never hold secret values (references only). Rows are kept
--                          for a day.
CREATE TABLE p_compute.replicas (
    id       TEXT        PRIMARY KEY,
    seen_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE p_compute.links (
    server_id     TEXT        PRIMARY KEY,
    replica_id    TEXT        NOT NULL,
    connected_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    info          JSONB       NOT NULL DEFAULT '{}'::jsonb
);

CREATE TABLE p_compute.node_commands (
    id               TEXT        PRIMARY KEY,
    server_id        TEXT        NOT NULL,
    idempotency_key  TEXT        NOT NULL,
    replica_id       TEXT        NOT NULL,
    command          JSONB       NOT NULL,
    result           JSONB,
    status           TEXT        NOT NULL CHECK (status IN ('pending', 'sent', 'done', 'failed')),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (server_id, idempotency_key)
);

CREATE INDEX node_commands_waiting ON p_compute.node_commands (replica_id, status, updated_at);
