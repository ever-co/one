-- An archived project's documents (and those filed under it) are hidden rather than deleted, so
-- unarchiving brings back its deployments and domains without waiting for new events.
ALTER TABLE p_search.documents ADD COLUMN IF NOT EXISTS hidden BOOLEAN NOT NULL DEFAULT false;
