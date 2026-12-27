-- The API key a version was saved with (spec 082 / H61): a run of a
-- version whose key has since been revoked or has expired is refused, as the key itself is.
ALTER TABLE p_flows.versions ADD COLUMN IF NOT EXISTS saved_with_key TEXT;
