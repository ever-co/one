-- Releases (spec 022 / H01 decisions 15–17): immutable rows, one per resolved workload of a
-- resource. A release holds non-secret configuration values and secret REFERENCES, never a secret
-- value. Expand only.

CREATE TABLE IF NOT EXISTS p_resources.releases (
    id             TEXT        PRIMARY KEY,               -- rel_<ULID>
    workspace_id   TEXT        NOT NULL,
    resource_id    TEXT        NOT NULL REFERENCES p_resources.resources(id),
    environment_id TEXT        NOT NULL,
    workload       JSONB       NOT NULL,
    workload_hash  TEXT        NOT NULL,
    config_hash    TEXT        NOT NULL,
    -- commit, ref, build id, image digests, the Zero deployment that recorded it.
    source         JSONB       NOT NULL DEFAULT '{}',
    reason         TEXT,
    created_by     TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS releases_resource ON p_resources.releases (resource_id, created_at DESC);
CREATE INDEX IF NOT EXISTS releases_workspace ON p_resources.releases (workspace_id, id);

-- The release each resource currently runs (moved by deployments, promotions and rollbacks);
-- retention always keeps it (decision 17).
ALTER TABLE p_resources.resources ADD COLUMN IF NOT EXISTS current_release_id TEXT;

-- Immutability: an UPDATE always fails; a DELETE fails unless the transaction declared itself a
-- retention prune or a purge (`SET LOCAL p_resources.release_delete = 'allow'`). The setting is a
-- guard against accidents, not a privilege boundary: only this plugin's role reaches the table.
CREATE OR REPLACE FUNCTION p_resources.releases_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('p_resources.release_delete', true) = 'allow' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'releases are immutable: % of release % refused', TG_OP, OLD.id
        USING ERRCODE = 'integrity_constraint_violation';
END
$$;

DROP TRIGGER IF EXISTS releases_immutable ON p_resources.releases;
CREATE TRIGGER releases_immutable
    BEFORE UPDATE OR DELETE ON p_resources.releases
    FOR EACH ROW EXECUTE FUNCTION p_resources.releases_immutable();
