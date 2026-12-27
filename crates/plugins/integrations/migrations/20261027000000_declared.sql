-- The `plugins:` list of the project's ever.yml, as `0 add` and `0 remove` last reported it.
-- A package with no plugin manifest (no `ever` block in its package.json) never shows in the
-- census, so this is how the catalogue knows it was added (R83).
ALTER TABLE p_integrations.snapshots ADD COLUMN IF NOT EXISTS declared JSONB;
