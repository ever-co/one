-- Identity: accounts, their emails and linked identities, sign-in tokens, sessions, API keys.
--
-- Secrets are stored ONLY as SHA-256 hashes of 256-bit random values:
-- a login link, a session cookie and an API key are each single-purpose bearer tokens, and the
-- database never holds anything a leak could replay. There are no passwords anywhere.

CREATE TABLE IF NOT EXISTS one_accounts (
    id          TEXT        PRIMARY KEY,
    name        TEXT        NOT NULL DEFAULT '',
    avatar_url  TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at  TIMESTAMPTZ
);

-- Every verified address an account owns. One primary per account. Addresses are stored
-- lower-cased; two accounts never share one (the link-by-verified-email rule depends on it).
CREATE TABLE IF NOT EXISTS one_emails (
    email       TEXT        PRIMARY KEY CHECK (email = lower(email)),
    account_id  TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    is_primary  BOOLEAN     NOT NULL DEFAULT false,
    verified_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS one_emails_account ON one_emails (account_id);
CREATE UNIQUE INDEX IF NOT EXISTS one_emails_one_primary ON one_emails (account_id) WHERE is_primary;

-- External identities (GitHub, Google, LinkedIn, Facebook, OIDC) linked to an account.
CREATE TABLE IF NOT EXISTS one_identities (
    id          TEXT        PRIMARY KEY,
    account_id  TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    provider    TEXT        NOT NULL,
    subject     TEXT        NOT NULL,
    email       TEXT,
    username    TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ,
    UNIQUE (provider, subject)
);
CREATE INDEX IF NOT EXISTS one_identities_account ON one_identities (account_id);

-- One-shot sign-in links. Consuming is the UPDATE that sets consumed_at, so two clicks race on a
-- row lock and exactly one wins.
CREATE TABLE IF NOT EXISTS one_login_tokens (
    token_hash  TEXT        PRIMARY KEY,
    email       TEXT        NOT NULL,
    redirect    TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ NOT NULL,
    consumed_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS one_login_tokens_email ON one_login_tokens (email, created_at DESC);

-- OAuth/OIDC round-trip state (CSRF + PKCE), short-lived.
CREATE TABLE IF NOT EXISTS one_oauth_states (
    state       TEXT        PRIMARY KEY,
    provider    TEXT        NOT NULL,
    verifier    TEXT        NOT NULL,
    redirect    TEXT,
    -- When set, the callback LINKS the identity to this signed-in account instead of signing in.
    link_account_id TEXT    REFERENCES one_accounts(id) ON DELETE CASCADE,
    expires_at  TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS one_sessions (
    id                  TEXT        PRIMARY KEY,
    token_hash          TEXT        NOT NULL UNIQUE,
    account_id          TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    active_workspace_id TEXT,
    -- How this session was established: `email` or an identity-provider id. Enterprise SSO
    -- enforcement (R24) compares it with the workspace's required provider.
    auth_method         TEXT        NOT NULL DEFAULT 'email',
    user_agent          TEXT,
    ip                  TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at          TIMESTAMPTZ NOT NULL,
    revoked_at          TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS one_sessions_account ON one_sessions (account_id) WHERE revoked_at IS NULL;

-- API keys: `one_<prefix>_<secret>`. The prefix identifies the row (and is safe to show); the
-- whole key is hashed. Always scoped to ONE workspace.
CREATE TABLE IF NOT EXISTS one_api_keys (
    id           TEXT        PRIMARY KEY,
    prefix       TEXT        NOT NULL UNIQUE,
    key_hash     TEXT        NOT NULL,
    account_id   TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    workspace_id TEXT        NOT NULL,
    name         TEXT        NOT NULL,
    -- Empty means "everything the owning member may do"; otherwise a narrowing list of tokens.
    scopes       TEXT[]      NOT NULL DEFAULT '{}',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ,
    expires_at   TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS one_api_keys_account ON one_api_keys (account_id);

-- Fixed-window rate-limit counters for auth endpoints (works without Valkey; self-host default).
CREATE TABLE IF NOT EXISTS one_rate_limits (
    bucket      TEXT        NOT NULL,
    window_start TIMESTAMPTZ NOT NULL,
    hits        INT         NOT NULL DEFAULT 0,
    PRIMARY KEY (bucket, window_start)
);
