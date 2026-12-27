-- Spec 044 decision 26a, Q-H23-11: a team's owners may require a second factor of
-- its members (default off).
ALTER TABLE one_workspaces
    ADD COLUMN IF NOT EXISTS require_second_factor BOOLEAN NOT NULL DEFAULT false;
