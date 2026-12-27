-- Spec 031 (H10) decisions 9-11: an environment's settings, among them its deploy block
-- (`{"deploy": {"windows": [...], "queue": "supersede"|"all", "concurrency": n}}`). Expand-only.
ALTER TABLE p_resources.environments ADD COLUMN IF NOT EXISTS settings JSONB NOT NULL DEFAULT '{}';
