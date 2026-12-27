-- Spec 044 / H23 decision 25: how long a support grant lasts once an owner approves it (1 to 72
-- hours; the approval sets `expires_at` from it), and the lookup of a staff account's live grant.
ALTER TABLE one_support_grants ADD COLUMN IF NOT EXISTS hours INT CHECK (hours BETWEEN 1 AND 72);
CREATE INDEX IF NOT EXISTS one_support_grants_staff
    ON one_support_grants (staff_account_id, workspace_id) WHERE status = 'approved';
