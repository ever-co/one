-- The replicas of an installation (spec 056 decisions 27 and 28a). Every `serve` and `worker`
-- process registers here before it serves or works, beats every 10 s, deletes its row when it stops,
-- and counts as gone after 30 s of silence. `consumes` maps each durable consumer whose wanted event
-- types are a list to that list: a pass stops before an event its consumer does not want that a live
-- replica of another build wants for a consumer of the same name, so a rolling upgrade never moves a
-- shared cursor past an event type only the newer build knows (decision 28a), for at most the bound.
CREATE TABLE IF NOT EXISTS one_replica (
    id            TEXT        PRIMARY KEY,
    role          TEXT        NOT NULL,
    version       TEXT        NOT NULL,
    build_commit  TEXT        NOT NULL DEFAULT '',
    host          TEXT        NOT NULL DEFAULT '',
    consumes      JSONB       NOT NULL DEFAULT '{}'::jsonb,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    seen_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- The events a pass moved past after holding before them for the bound (`ONE_CONSUMER_HOLD_MAX`,
-- decision 28a), and the later events of the same type it then passed at once: a live replica of
-- another build wanted each, none took it, so no consumer of that name handled it. One row per
-- consumer and event, kept 30 days (the replicas' beat deletes older ones); the metrics show each
-- consumer's count of those days beside its lag.
CREATE TABLE IF NOT EXISTS one_consumer_passed (
    consumer    TEXT        NOT NULL,
    event_id    TEXT        NOT NULL,
    event_type  TEXT        NOT NULL,
    builds      TEXT        NOT NULL DEFAULT '',
    passed_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (consumer, event_id)
);
CREATE INDEX IF NOT EXISTS one_consumer_passed_at ON one_consumer_passed (passed_at);
