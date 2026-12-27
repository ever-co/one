-- The order lines are stored in, for the log drains. A line's `ts` is the clock of the server that
-- wrote it, so a line may be stored after one with a later `ts` was delivered, and a drain that
-- followed `ts` never sent it. `xid` is the transaction that stored the line: a drain reads only
-- transactions below its snapshot's xmin, and no line can be stored behind it there (the outbox's
-- rule, `ever_one_db::read_after`).
--
-- NULL: stored before this column. The column and its default are two statements on purpose:
-- neither writes a row, so the exclusive lock lasts a moment however large the partitions are.
ALTER TABLE p_logs.lines ADD COLUMN IF NOT EXISTS xid xid8;
ALTER TABLE p_logs.lines ALTER COLUMN xid SET DEFAULT pg_current_xact_id();
