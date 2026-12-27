-- Spec 027 / H06 decision 12a: the installation's own zones (the generated hosts' zone,
-- `ever.sh` on the hosted service, or a self-host's) connect through the `domains` plugin's
-- settings, not through a workspace. Their rows have no workspace and no sealed token: the token
-- is read from the environment variable the settings name, each time the zone is synced. Their
-- managed records belong to no workspace either: no team sees or confirms them.
ALTER TABLE p_domains.dns_providers
    ALTER COLUMN workspace_id DROP NOT NULL,
    ALTER COLUMN token_sealed DROP NOT NULL,
    ADD CONSTRAINT dns_providers_installation
        CHECK ((workspace_id IS NULL) = (token_sealed IS NULL));

ALTER TABLE p_domains.managed_records
    ALTER COLUMN workspace_id DROP NOT NULL;
