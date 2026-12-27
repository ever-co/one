-- Spec 027 / H06 decision 4a: an `oidc` gate's one-time code names the group that let
-- the person in, when one did (its session is `oidc`, its account the verified address), so the
-- token can be checked again against the route's groups.
ALTER TABLE p_domains.gate_codes ADD COLUMN IF NOT EXISTS oidc_group TEXT;
