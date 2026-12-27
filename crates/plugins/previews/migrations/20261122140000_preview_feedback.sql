-- Spec 033 / H12: the pull-request feedback coalescer. A group whose feedback job is
-- due carries its due time; NULL when none is (one job per group at a time).
ALTER TABLE p_previews.previews ADD COLUMN IF NOT EXISTS feedback_due_at TIMESTAMPTZ;
