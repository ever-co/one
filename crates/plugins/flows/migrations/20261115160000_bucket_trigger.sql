-- spec 082 / H61: the trigger a bucket's newest event matched under (its
-- kind and its filter as saved), so a bucket whose trigger changed before it fires is recorded
-- skipped (`trigger_changed`) instead of firing under the new one. NULL for a bucket from before.
ALTER TABLE p_flows.buckets ADD COLUMN IF NOT EXISTS trigger_kind TEXT;
ALTER TABLE p_flows.buckets ADD COLUMN IF NOT EXISTS trigger_filter JSONB;
