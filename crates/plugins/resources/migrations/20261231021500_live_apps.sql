-- H68 decision 50. Only the current release is known to have run before
-- this migration. Never infer a successful rollout from a build timestamp.
CREATE TABLE IF NOT EXISTS p_resources.live_apps (
    resource_id TEXT PRIMARY KEY REFERENCES p_resources.resources(id) ON DELETE CASCADE,
    recent TEXT[] NOT NULL CHECK (cardinality(recent) BETWEEN 1 AND 10)
);

INSERT INTO p_resources.live_apps (resource_id,recent)
    SELECT r.id, ARRAY[l.id] FROM p_resources.resources r
    JOIN p_resources.releases l ON l.id=r.current_release_id AND l.resource_id=r.id
    WHERE r.kind='app'
    ON CONFLICT (resource_id) DO NOTHING;
