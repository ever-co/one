-- Non-secret immutable request. Only the child id and the gateway's
-- separate rights question are learned while the deployment runs.
CREATE TABLE IF NOT EXISTS p_deployments.private_app_orders (
    deployment_id TEXT PRIMARY KEY REFERENCES p_deployments.deployments(id),
    request JSONB NOT NULL,
    rollout_id TEXT UNIQUE,
    question TEXT
);
