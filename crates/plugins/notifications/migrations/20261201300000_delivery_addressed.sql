-- Spec 038 / H17. Whom a delivery addresses (an email delivery's `recipients` and
-- `fixed`), kept with it: a replay sends it again to the same, and a plugin's role may not
-- read a queued job's payload.
ALTER TABLE p_notifications.deliveries ADD COLUMN IF NOT EXISTS addressed JSONB NOT NULL DEFAULT '{}';
