-- Spec 033 / H12 decision 21: when a group last passed the `max_active` gate. A group
-- that holds one of its project's slots has it; a `limited` or `pending_approval` one has not
-- passed yet. Groups that ran before the gate existed hold their slot.
ALTER TABLE p_previews.previews ADD COLUMN IF NOT EXISTS admitted_at TIMESTAMPTZ;
UPDATE p_previews.previews SET admitted_at = created_at
 WHERE admitted_at IS NULL AND status IN ('creating', 'ready', 'failed', 'sleeping');
