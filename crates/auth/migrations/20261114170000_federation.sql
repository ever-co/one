-- Spec 044 / H23 decision 16: keyless CI federation. A service account's trust rules: a token from
-- `issuer` whose audience and claims match one of them is exchanged for a 15-minute key of the
-- account (`one_api_keys.kind = 'federated'`).
CREATE TABLE IF NOT EXISTS one_federation_rules (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    account_id    TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    issuer        TEXT        NOT NULL,
    -- NULL: the installation's own API URL.
    audience      TEXT,
    -- {claim: exact value or glob}; at least one names the repository or project.
    claims        JSONB       NOT NULL,
    created_by    TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS one_federation_rules_account ON one_federation_rules (account_id);
