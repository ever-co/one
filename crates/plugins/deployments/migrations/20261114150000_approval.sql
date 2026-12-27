-- Spec 031 (H10) decision 22: what a deployment waiting for approval needs (how many, from
-- whom, how recent a sign-in), for the approve and reject actions. Expand-only.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS approval JSONB;
