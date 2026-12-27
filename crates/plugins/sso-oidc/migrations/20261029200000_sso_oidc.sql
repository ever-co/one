-- Enterprise SSO per workspace (R24, spec 011 §1.6).

-- One IdP per team (v1). `issuer` and `client_id` never change: a new IdP is a new row (D2).
CREATE TABLE IF NOT EXISTS p_sso_oidc.configs (
    id                     TEXT        PRIMARY KEY,           -- ULID; the method is `sso:<id>`
    workspace_id           TEXT        NOT NULL UNIQUE,
    label                  TEXT        NOT NULL,              -- "Acme SSO" (button text)
    issuer                 TEXT        NOT NULL,
    client_id              TEXT        NOT NULL,
    client_secret_sealed   TEXT,                              -- AAD `sso-oidc:{workspace_id}:{id}`; NULL = public client
    token_auth             TEXT        NOT NULL DEFAULT 'client_secret_basic'
                           CHECK (token_auth IN ('client_secret_basic', 'client_secret_post', 'none')),
    authorization_endpoint TEXT,                              -- from discovery, checked (D11)
    token_endpoint         TEXT,
    userinfo_endpoint      TEXT,
    signing_algs           TEXT[]      NOT NULL DEFAULT '{}',
    iss_param_supported    BOOLEAN     NOT NULL DEFAULT false,  -- RFC 9207
    metadata_checked_at    TIMESTAMPTZ,
    status                 TEXT        NOT NULL DEFAULT 'draft'
                           CHECK (status IN ('draft', 'active', 'disabled')),
    email_trust            TEXT        NOT NULL DEFAULT 'claim' CHECK (email_trust IN ('claim', 'domain')),
    jit_role               TEXT,                              -- NULL = invitations only (D7)
    session_hours          INT         NOT NULL DEFAULT 12 CHECK (session_hours BETWEEN 1 AND 720),
    created_by             TEXT        NOT NULL,
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at             TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Email domains the team proved by DNS (D4). A verified name belongs to one team.
CREATE TABLE IF NOT EXISTS p_sso_oidc.domains (
    id              TEXT        PRIMARY KEY,
    workspace_id    TEXT        NOT NULL,
    name            TEXT        NOT NULL,
    record_name     TEXT        NOT NULL,                     -- `_ever-sso.<name>`
    record_value    TEXT        NOT NULL,                     -- `ever-sso=<32 hex>`
    status          TEXT        NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'verified', 'failed')),
    verified_at     TIMESTAMPTZ,
    last_checked_at TIMESTAMPTZ,
    created_by      TEXT        NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);
CREATE UNIQUE INDEX IF NOT EXISTS domains_verified_once ON p_sso_oidc.domains (name) WHERE status = 'verified';

-- Bindings: which account a (config, sub) signs in as (I1). Never looked up by email.
CREATE TABLE IF NOT EXISTS p_sso_oidc.identities (
    config_id       TEXT        NOT NULL REFERENCES p_sso_oidc.configs(id) ON DELETE CASCADE,
    subject         TEXT        NOT NULL CHECK (length(subject) BETWEEN 1 AND 255),
    issuer          TEXT        NOT NULL,                     -- recorded for audit; equals the config's
    workspace_id    TEXT        NOT NULL,
    account_id      TEXT        NOT NULL,
    email           TEXT,                                     -- last asserted; display only
    via             TEXT        NOT NULL CHECK (via IN ('session', 'jit', 'invitation')),
    removed_at      TIMESTAMPTZ,                              -- member removed or left: no JIT until re-invited
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at    TIMESTAMPTZ,
    PRIMARY KEY (config_id, subject),
    UNIQUE (config_id, account_id)                            -- one IdP identity per account per team
);
CREATE INDEX IF NOT EXISTS identities_account ON p_sso_oidc.identities (account_id);

-- One sign-in or link round trip: single use, ten minutes, bound to one config (D10).
CREATE TABLE IF NOT EXISTS p_sso_oidc.flows (
    state_hash      TEXT        PRIMARY KEY,                  -- SHA-256 of the state; the raw state is in the flow cookie
    config_id       TEXT        NOT NULL,
    workspace_id    TEXT        NOT NULL,
    verifier        TEXT        NOT NULL,
    nonce           TEXT        NOT NULL,
    redirect        TEXT,
    link_account_id TEXT,                                     -- set for a link (step-up) flow
    link_session_id TEXT,
    expires_at      TIMESTAMPTZ NOT NULL
);
