-- The mail the core's strip pass has yet to look at: `mail.send` jobs whose payload still holds a
-- message, sealed or plain. It stays small, because it holds only mail waiting to be sent and what
-- the pass will strip next, so the pass never scans the queue's whole history. The queue is the
-- core's, so the index and the pass are too (spec 010: no plugin reads or alters `one_job`).
--
-- Built inside the migration, under a SHARE lock on `one_job` that holds job writes for as long
-- as the scan takes. On an empty queue that is nothing; an installation with a long queue
-- history would build it beforehand with
-- `CREATE INDEX CONCURRENTLY IF NOT EXISTS` (the same statement), and this is then a no-op.
CREATE INDEX IF NOT EXISTS one_job_mail_unstripped ON one_job (id)
    WHERE kind = 'mail.send' AND (payload ? 'sealed' OR payload ? 'to');
