-- Spec 011 D9: the sign-in method the approving session satisfied in the team, and until when.
-- The grant's keys record the method, and a grant approved under a team's SSO never outlives it.
ALTER TABLE p_mcp.codes ADD COLUMN IF NOT EXISTS auth_method TEXT;
ALTER TABLE p_mcp.codes ADD COLUMN IF NOT EXISTS method_until TIMESTAMPTZ;
ALTER TABLE p_mcp.grants ADD COLUMN IF NOT EXISTS auth_method TEXT;
