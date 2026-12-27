-- Spec 038 / H17 decisions 21 to 23. What noise control remembers per (channel, dedupe key)
-- besides when it last sent: the state it sent, the last notice it saw (sent when a flapping key
-- settles in another state), and whether the open condition is acknowledged. A grouped delivery
-- keeps when its group's message is due.
ALTER TABLE p_notifications.throttle
    ADD COLUMN IF NOT EXISTS last_state      TEXT,
    ADD COLUMN IF NOT EXISTS seen_notice     TEXT,
    ADD COLUMN IF NOT EXISTS acknowledged_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS throttle_key ON p_notifications.throttle (dedupe_key);

ALTER TABLE p_notifications.deliveries ADD COLUMN IF NOT EXISTS group_due_at TIMESTAMPTZ;
