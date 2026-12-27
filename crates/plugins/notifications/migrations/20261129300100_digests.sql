-- Spec 038 / H17 decisions 24 and 25. A team channel's digest time (`{cadence, at,
-- timezone}`, hourly when unset), and digest items per person: an email channel's notice waits
-- in each person's own digest or quiet hours. Items go with their notice when it is pruned.
ALTER TABLE p_notifications.channels ADD COLUMN IF NOT EXISTS digest JSONB;

ALTER TABLE p_notifications.digest_items ADD COLUMN IF NOT EXISTS account_id TEXT NOT NULL DEFAULT '';
ALTER TABLE p_notifications.digest_items DROP CONSTRAINT IF EXISTS digest_items_pkey;
ALTER TABLE p_notifications.digest_items
    ADD CONSTRAINT digest_items_pkey PRIMARY KEY (channel_id, notice_id, account_id);
ALTER TABLE p_notifications.digest_items
    ADD CONSTRAINT digest_items_notice FOREIGN KEY (notice_id)
        REFERENCES p_notifications.notices (id) ON DELETE CASCADE NOT VALID;
CREATE INDEX IF NOT EXISTS digest_items_owner
    ON p_notifications.digest_items (channel_id, account_id, due_at);
