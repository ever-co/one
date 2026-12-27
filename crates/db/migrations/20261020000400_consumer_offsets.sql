-- Durable event consumers: each one's cursor into the outbox (ULIDs sort by creation time).
CREATE TABLE IF NOT EXISTS one_consumer_offsets (
    consumer    TEXT        PRIMARY KEY,
    last_id     TEXT        NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
