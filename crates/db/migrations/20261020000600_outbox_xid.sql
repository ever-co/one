-- The writing transaction of every outbox row. Row ids are ULIDs taken at insert time, so they do
-- not follow commit order; a reader that lost its LISTEN connection catches up by transaction id
-- instead: every transaction below `pg_snapshot_xmin` of a snapshot it took while listening has
-- finished and was announced, so it re-reads only rows at or above that horizon.
ALTER TABLE one_outbox ADD COLUMN IF NOT EXISTS xid xid8 NOT NULL DEFAULT pg_current_xact_id();
CREATE INDEX IF NOT EXISTS one_outbox_xid ON one_outbox (xid);
