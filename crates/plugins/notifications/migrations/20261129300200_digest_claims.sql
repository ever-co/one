-- Spec 038 / H17 decision 38. A digest job claims the items it sends for a short while,
-- so two due digests of one channel (a catch-up after a pause, run by two workers) never list a
-- notice twice. A claim that outlives its run (the process stopped) lapses.
ALTER TABLE p_notifications.digest_items ADD COLUMN IF NOT EXISTS claimed_until TIMESTAMPTZ;
