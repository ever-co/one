-- Spec 044 / H23 decision 8: the ID token claim whose values put a member in the team's groups
-- (each group's `sso_group`) at every sign-in. NULL: no sync.
ALTER TABLE p_sso_oidc.configs ADD COLUMN IF NOT EXISTS groups_claim TEXT DEFAULT 'groups';
