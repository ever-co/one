-- What a run of a version is held to (spec 082 / H61): the permissions its saver
-- held when saving (a key's scopes applied), the sign-in method the saver had satisfied, and whether
-- the save came from a team's single sign-on session. A run acts with at most these.
ALTER TABLE p_flows.versions ADD COLUMN IF NOT EXISTS granted TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE p_flows.versions ADD COLUMN IF NOT EXISTS sign_in_method TEXT;
ALTER TABLE p_flows.versions ADD COLUMN IF NOT EXISTS team_sso BOOLEAN NOT NULL DEFAULT false;

-- A hook's secret is revealed once, over REST only (never in an action's answer, which the
-- assistant and MCP clients keep and pass to a model).
ALTER TABLE p_flows.hooks ADD COLUMN IF NOT EXISTS revealed_at TIMESTAMPTZ;
