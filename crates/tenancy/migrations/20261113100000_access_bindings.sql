-- Spec 044 / H23: groups, role bindings, the bindings an invitation carries, and staff
-- support grants. Expand-only: nothing existing changes shape.

-- `guest` becomes a base role in code (`roles::BASE_ROLES`); a custom role may not take its name.
-- NOT VALID: a custom role named `guest` made before this rule keeps working until renamed.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'one_roles_not_guest') THEN
        ALTER TABLE one_roles ADD CONSTRAINT one_roles_not_guest CHECK (name <> 'guest') NOT VALID;
    END IF;
END $$;

-- Groups: team-level sets of members (flat, at most 200 per workspace, decision 8). A
-- membership comes from a person (`manual`) or from an SSO group claim (`sso`).
CREATE TABLE IF NOT EXISTS one_groups (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    name          TEXT        NOT NULL CHECK (name ~ '^[a-z][a-z0-9-]{0,40}$'),
    description   TEXT,
    sso_group     TEXT,
    created_by    TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);

CREATE TABLE IF NOT EXISTS one_group_members (
    group_id      TEXT        NOT NULL REFERENCES one_groups(id) ON DELETE CASCADE,
    account_id    TEXT        NOT NULL,
    source        TEXT        NOT NULL CHECK (source IN ('manual', 'sso')),
    added_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, account_id, source)
);
CREATE INDEX IF NOT EXISTS one_group_members_account ON one_group_members (account_id);

-- Role bindings (decisions 1, 2, 5, 6). An environment or resource binding records its
-- ancestors, so its holder sees the project (and environment) it is inside.
CREATE TABLE IF NOT EXISTS one_role_bindings (
    id                    TEXT        PRIMARY KEY,
    workspace_id          TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    subject_kind          TEXT        NOT NULL CHECK (subject_kind IN ('account', 'group')),
    subject_id            TEXT        NOT NULL,
    grant_kind            TEXT        NOT NULL CHECK (grant_kind IN ('preset', 'level', 'custom_role')),
    grant_name            TEXT        NOT NULL,
    scope_kind            TEXT        NOT NULL
                          CHECK (scope_kind IN ('workspace', 'project', 'environment', 'resource', 'target')),
    scope_id              TEXT,
    scope_project_id      TEXT,
    scope_environment_id  TEXT,
    condition             JSONB,
    source                TEXT        NOT NULL DEFAULT 'manual'
                          CHECK (source IN ('manual', 'invitation', 'support')),
    support_grant_id      TEXT,
    expires_at            TIMESTAMPTZ,
    created_by            TEXT        NOT NULL,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((scope_kind = 'workspace') = (scope_id IS NULL)),
    CHECK (scope_kind NOT IN ('environment', 'resource') OR scope_project_id IS NOT NULL),
    CHECK (scope_kind <> 'resource' OR scope_environment_id IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS one_role_bindings_subject
    ON one_role_bindings (workspace_id, subject_kind, subject_id);
CREATE INDEX IF NOT EXISTS one_role_bindings_scope
    ON one_role_bindings (workspace_id, scope_kind, scope_id);

-- Bindings an invitation carries, applied when it is accepted (decision 1).
CREATE TABLE IF NOT EXISTS one_invitation_bindings (
    invitation_id  TEXT  NOT NULL REFERENCES one_invitations(id) ON DELETE CASCADE,
    binding        JSONB NOT NULL
);
CREATE INDEX IF NOT EXISTS one_invitation_bindings_invitation ON one_invitation_bindings (invitation_id);

-- Staff support access a workspace owner approves (decision 25; no impersonation).
CREATE TABLE IF NOT EXISTS one_support_grants (
    id                TEXT        PRIMARY KEY,
    workspace_id      TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    staff_account_id  TEXT        NOT NULL,
    scopes            JSONB       NOT NULL,
    level             TEXT        NOT NULL CHECK (level IN ('viewer', 'operator')),
    reason            TEXT        NOT NULL,
    status            TEXT        NOT NULL
                      CHECK (status IN ('requested', 'approved', 'rejected', 'revoked', 'expired')),
    requested_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_by        TEXT,
    decided_at        TIMESTAMPTZ,
    expires_at        TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS one_support_grants_workspace ON one_support_grants (workspace_id, status);
