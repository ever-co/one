-- A connection through an installation of a workspace's own App (spec 029 / H08 decision 7):
-- the App (`p_sources.apps`) its installation tokens are minted with. NULL for the platform's App
-- and every other kind.
ALTER TABLE p_sources.connections ADD COLUMN IF NOT EXISTS app_id TEXT;
