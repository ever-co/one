-- Domain events are applied in their topic's order, whatever order they arrive in. Durable consumers
-- read events in the order their transactions took their ids, which two writers of one topic can
-- invert. Each row keeps the topic sequence of the last event applied to it, and a detach keeps the
-- row, marked, so an older attach that arrives after it is not applied over it. A failed domain is
-- remembered by name, so an attach older than the failure, arriving after it, is not applied either.
ALTER TABLE p_hosting.domains ADD COLUMN IF NOT EXISTS seq BIGINT NOT NULL DEFAULT 0;
ALTER TABLE p_hosting.domains ADD COLUMN IF NOT EXISTS detached BOOLEAN NOT NULL DEFAULT false;
CREATE TABLE IF NOT EXISTS p_hosting.domain_failures (
    workspace_id TEXT   NOT NULL,
    name         TEXT   NOT NULL,
    seq          BIGINT NOT NULL,
    PRIMARY KEY (workspace_id, name)
);
