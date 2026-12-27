-- Spec 013: node time is dated by the span it covers. `at` is its end; `since`
-- its start (presence: the same as `at`), so a closed period's node time never opens the next
-- period's minimum.
ALTER TABLE p_billing.node_minutes ADD COLUMN IF NOT EXISTS since TIMESTAMPTZ;
