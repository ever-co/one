-- A durable consumer's cursor is the (xid, id) of the last event it was handed, and it reads only
-- events whose writing transaction is below its snapshot's xmin: every such transaction has
-- finished, and every one still to commit has an xid at or above it, so no event can commit behind
-- the cursor. The id alone cannot say that: ULIDs are minted inside the writing transaction, not
-- at commit, so a cursor of ids alone would have to wait out a settle window and hope.
ALTER TABLE one_consumer_offsets ADD COLUMN IF NOT EXISTS last_xid xid8;
CREATE INDEX IF NOT EXISTS one_outbox_xid_id ON one_outbox (xid, id);
-- A cursor saved before this restarts at the oldest transaction that wrote an event after it, or
-- the oldest still running: it may be handed a few events again, never miss one.
UPDATE one_consumer_offsets c
   SET last_xid = LEAST(pg_snapshot_xmin(pg_current_snapshot()),
                        -- `OFFSET 0` keeps the scan to the id range after the cursor.
                        (SELECT x FROM (SELECT o.xid AS x FROM one_outbox o
                                         WHERE o.id > c.last_id OFFSET 0) s
                          ORDER BY x LIMIT 1)),
       last_id = ''
 WHERE last_xid IS NULL;
