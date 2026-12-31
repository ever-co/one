-- H68 decision 41. The same key can be trusted independently by two workspaces.
-- Revoking it is permanent for this workspace. Retain the prior decision for audit.
CREATE TABLE IF NOT EXISTS p_app_document.signers (
    workspace_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL CHECK (fingerprint ~ '^sha256:[0-9a-f]{64}$'),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    kid TEXT NOT NULL CHECK (kid=substring(fingerprint FROM 8 FOR 16)),
    public_jwk JSONB NOT NULL CHECK (jsonb_typeof(public_jwk)='object' AND
        public_jwk ? 'kid' AND public_jwk->>'kid'=kid AND NOT (public_jwk ? 'd')),
    from_at TIMESTAMPTZ NOT NULL,
    until_at TIMESTAMPTZ NOT NULL,
    added_by TEXT NOT NULL,
    added_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    withdrawn_at TIMESTAMPTZ,
    withdrawn_by TEXT,
    PRIMARY KEY (workspace_id, kid),
    UNIQUE (workspace_id, fingerprint),
    CHECK (until_at > from_at),
    CHECK ((withdrawn_at IS NULL) = (withdrawn_by IS NULL))
);
