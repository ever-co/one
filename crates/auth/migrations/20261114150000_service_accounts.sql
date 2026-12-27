-- Spec 044 / H23 decision 13: a service account belongs to one workspace, and its name is unique
-- among that workspace's live service accounts. Expand-only: people have no such workspace.
ALTER TABLE one_accounts ADD COLUMN IF NOT EXISTS service_workspace_id TEXT;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'one_accounts_service_workspace') THEN
        ALTER TABLE one_accounts ADD CONSTRAINT one_accounts_service_workspace
            CHECK ((kind = 'service') = (service_workspace_id IS NOT NULL));
    END IF;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS one_accounts_service_name
    ON one_accounts (service_workspace_id, name) WHERE kind = 'service' AND deleted_at IS NULL;
