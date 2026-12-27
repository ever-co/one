-- A person's GitLab connection (tokens SEALED, row-bound AAD), the repos the platform watches
-- (push hook + whose token reads them), and hook deliveries seen.
CREATE TABLE IF NOT EXISTS p_vcs_gitlab.connections (
    account_id     TEXT        PRIMARY KEY REFERENCES one_accounts(id) ON DELETE CASCADE,
    gitlab_user_id TEXT        NOT NULL,
    login          TEXT        NOT NULL,
    avatar_url     TEXT,
    access_token   TEXT        NOT NULL,
    refresh_token  TEXT,
    expires_at     TIMESTAMPTZ,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS p_vcs_gitlab.watches (
    path        TEXT        PRIMARY KEY,
    project_id  BIGINT      NOT NULL,
    account_id  TEXT        NOT NULL,
    hook_id     BIGINT      NOT NULL,
    secret_hash TEXT        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS p_vcs_gitlab.deliveries (
    delivery_id TEXT        PRIMARY KEY,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
