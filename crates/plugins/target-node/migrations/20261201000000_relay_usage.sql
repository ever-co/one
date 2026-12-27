-- Spec 027 / H06 decision 17: the bytes nodes without public ingress served through
-- One's relay, per target and day, added when each stream ends. What a plan's cap reads (H24)
-- goes through the relay's meters; this is the relay's own count.
--
-- `streams`     client connections carried.
-- `bytes_up`    from the node to clients.
-- `bytes_down`  from clients to the node.
CREATE TABLE p_target_node.relay_usage (
    target_id    TEXT        NOT NULL,
    day          DATE        NOT NULL,
    workspace_id TEXT,
    streams      BIGINT      NOT NULL DEFAULT 0,
    bytes_up     BIGINT      NOT NULL DEFAULT 0,
    bytes_down   BIGINT      NOT NULL DEFAULT 0,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (target_id, day)
);
