-- One independently approved private App per deployment. H06 remains the
-- owner of the actual hostname. No session token or package bytes live here.
CREATE TABLE IF NOT EXISTS p_deployments.private_app_claims (
    deployment_id TEXT PRIMARY KEY REFERENCES p_deployments.deployments(id),
    rollout_id TEXT NOT NULL UNIQUE,
    decision_hash TEXT NOT NULL,
    account_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    team_session BOOLEAN NOT NULL,
    confirmed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at TIMESTAMPTZ
);
