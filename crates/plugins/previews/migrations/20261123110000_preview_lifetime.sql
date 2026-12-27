-- Spec 033 / H12 decision 22: when a sleeping group was last woken, so
-- `previews.expire` puts it to sleep again only `sleep_after_hours` after that.
ALTER TABLE p_previews.previews ADD COLUMN IF NOT EXISTS woken_at TIMESTAMPTZ;
