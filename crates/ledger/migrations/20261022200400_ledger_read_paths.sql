-- Read path for per-account sums (the boards' "earned" column, wallet views, balance()).
--
-- Postings are written append-only and summed by account for ever after. Without this index a
-- per-account sum is a sequential scan of the whole postings table — invisible on test data,
-- multi-second against a 2.7M-posting corpus (measure at 100k+ postings; this is the index
-- that measurement exists to force).
CREATE INDEX IF NOT EXISTS ledger_posting_account ON ledger_posting (account_id);
