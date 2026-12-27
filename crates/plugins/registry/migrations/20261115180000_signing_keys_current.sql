-- One current signing key per workspace (spec 032 decision 31): two first builds at once must not
-- make two. Retired keys stay, to verify what they signed.
CREATE UNIQUE INDEX IF NOT EXISTS signing_keys_current
    ON p_registry.signing_keys (workspace_id) WHERE retired_at IS NULL;
