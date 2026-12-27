-- Spec 038 / H17 decision 19: a token bucket per channel, refilled at the rate of the
-- channel kind's `limits()`, and when a burst's grouped deliveries went out in their summary.
CREATE TABLE IF NOT EXISTS p_notifications.buckets (
    channel_id   TEXT PRIMARY KEY REFERENCES p_notifications.channels (id) ON DELETE CASCADE,
    tokens       DOUBLE PRECISION NOT NULL,
    refreshed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE p_notifications.deliveries ADD COLUMN IF NOT EXISTS summarized_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS deliveries_channel_recent
    ON p_notifications.deliveries (channel_id, created_at);
