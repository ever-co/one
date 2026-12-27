-- Spec 044 / H23 decision 25: the support grant a staff member acted under, so every entry they
-- write in a customer's team names it. Expand-only; older rows keep NULL.
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS support_grant_id TEXT;
CREATE INDEX IF NOT EXISTS one_audit_support_grant_id
    ON one_audit (support_grant_id) WHERE support_grant_id IS NOT NULL;
