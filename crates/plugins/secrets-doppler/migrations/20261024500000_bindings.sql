-- Doppler bindings: per team (scope '_team') or per project, each with its own service token
-- (sealed, ONE_SEAL_KEYS) and the Doppler config for each environment.
CREATE TABLE IF NOT EXISTS p_secrets_doppler.bindings (
    workspace_id    TEXT        NOT NULL,
    scope           TEXT        NOT NULL,
    doppler_project TEXT        NOT NULL,
    configs         JSONB       NOT NULL,
    token_sealed    TEXT        NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, scope)
);
