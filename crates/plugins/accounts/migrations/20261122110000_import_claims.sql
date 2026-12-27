-- The account whose apply took an import (`applying`): only it finishes a try that stopped
-- between taking the import and recording its flow. Cleared when the import
-- is given back.
ALTER TABLE p_accounts.imports ADD COLUMN IF NOT EXISTS claimed_by TEXT;
