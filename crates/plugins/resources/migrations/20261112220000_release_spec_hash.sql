-- Spec 024 / H03 decision 12: a rollout reports the generation its target converged to. That is
-- the resource's newest generation only when the release that went live was cut from the spec
-- as it stands, so a release records the hash of the spec it was made from. Nullable: releases
-- from before have none (and are taken as current). Expand only; set once, at insert.
ALTER TABLE p_resources.releases ADD COLUMN IF NOT EXISTS spec_hash TEXT;
