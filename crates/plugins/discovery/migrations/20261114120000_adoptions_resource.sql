-- The orphan sweep (`discovery.orphans`) asks, per `adopted`
-- resource, whether an adoption in force names it.
CREATE INDEX IF NOT EXISTS adoptions_resource
    ON p_discovery.adoptions (workspace_id, resource)
    WHERE resource IS NOT NULL AND released_at IS NULL;
