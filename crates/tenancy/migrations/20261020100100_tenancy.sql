-- Tenancy: workspaces (teams), memberships, custom roles, invitations.
--
-- Role semantics, enforced everywhere: a membership's role is a BASE role
-- (owner | admin | member | viewer) or the name of a CUSTOM role defined in the same workspace.

CREATE TABLE IF NOT EXISTS one_workspaces (
    id               TEXT        PRIMARY KEY,
    slug             TEXT        NOT NULL UNIQUE CHECK (slug ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    name             TEXT        NOT NULL,
    personal         BOOLEAN     NOT NULL DEFAULT false,
    owner_account_id TEXT        NOT NULL REFERENCES one_accounts(id),
    -- Enterprise SSO (R24): when set, members must sign in through this OIDC provider id.
    sso_provider     TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at       TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS one_workspaces_owner ON one_workspaces (owner_account_id);

CREATE TABLE IF NOT EXISTS one_memberships (
    workspace_id TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    account_id   TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    role         TEXT        NOT NULL DEFAULT 'member',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, account_id)
);
CREATE INDEX IF NOT EXISTS one_memberships_account ON one_memberships (account_id);

CREATE TABLE IF NOT EXISTS one_roles (
    workspace_id TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    name         TEXT        NOT NULL CHECK (name ~ '^[a-z][a-z0-9-]{0,31}$'
                                             AND name NOT IN ('owner', 'admin', 'member', 'viewer')),
    label        TEXT,
    permissions  TEXT[]      NOT NULL DEFAULT '{}',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, name)
);

CREATE TABLE IF NOT EXISTS one_invitations (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    email        TEXT        NOT NULL CHECK (email = lower(email)),
    role         TEXT        NOT NULL,
    token_hash   TEXT        NOT NULL UNIQUE,
    invited_by   TEXT        NOT NULL REFERENCES one_accounts(id),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ NOT NULL,
    accepted_at  TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS one_invitations_workspace ON one_invitations (workspace_id) WHERE accepted_at IS NULL AND revoked_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS one_invitations_pending ON one_invitations (workspace_id, email) WHERE accepted_at IS NULL AND revoked_at IS NULL;
