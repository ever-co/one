-- Poison events: a consumer that keeps failing on one event must not stall every event behind it
-- (nor retry it forever). Failures are counted per (consumer, event); after enough attempts over
-- enough time the event is dead-lettered here and the consumer moves on.
CREATE TABLE IF NOT EXISTS one_consumer_failures (
    consumer        TEXT        NOT NULL,
    event_id        TEXT        NOT NULL,
    event_type      TEXT        NOT NULL,
    attempts        INTEGER     NOT NULL DEFAULT 1,
    last_error      TEXT        NOT NULL,
    first_failed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_failed_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    dead_at         TIMESTAMPTZ,
    PRIMARY KEY (consumer, event_id)
);
CREATE INDEX IF NOT EXISTS one_consumer_failures_dead ON one_consumer_failures (dead_at)
    WHERE dead_at IS NOT NULL;
