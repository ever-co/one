-- AI cost from a session's agent spans (R110) and bring-your-own-key (R124).
-- `otlp_hash`: the session's write-only OTLP token, hashed. `byok`: the team's own model key ran
-- this session, so its AI cost is the team's own and is not metered.
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS otlp_hash TEXT;
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS byok BOOLEAN NOT NULL DEFAULT false;
CREATE INDEX IF NOT EXISTS sessions_otlp ON p_console.sessions (otlp_hash)
    WHERE otlp_hash IS NOT NULL;
-- Each span counted once, however often the exporter retries.
CREATE TABLE IF NOT EXISTS p_console.ai_spans (
    session_id     TEXT        NOT NULL REFERENCES p_console.sessions(id) ON DELETE CASCADE,
    span_id        TEXT        NOT NULL,
    cost_micro_usd BIGINT      NOT NULL,
    at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (session_id, span_id)
);
