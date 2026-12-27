-- Spec 011 D9: the sign-in method the approving session satisfied in the team; the key issued
-- for the code records it, so a team's sign-in requirement covers keys too.
ALTER TABLE p_cli.device_codes ADD COLUMN IF NOT EXISTS auth_method TEXT;
