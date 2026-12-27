-- Spec 031 (H10) decision 7: a deploy hook's calls in the current minute (30 a minute).
-- Expand-only.
ALTER TABLE p_deployments.hooks ADD COLUMN IF NOT EXISTS calls INT NOT NULL DEFAULT 0;
ALTER TABLE p_deployments.hooks ADD COLUMN IF NOT EXISTS calls_since TIMESTAMPTZ;
