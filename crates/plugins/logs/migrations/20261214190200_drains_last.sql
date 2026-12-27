-- The last line a durable drain was handed, in the order lines are stored: `(xid, ts, id)`.
--
-- `last_xid` is NULL on the drains there are now: they first finish the lines stored before
-- `lines.xid`, by time after `(cursor_ts, cursor_id)`, as they always did. No such line can appear
-- any more, so none is skipped and none is sent again; then they go on in the stored order. A drain
-- made from now on starts at the oldest transaction still running.
--
-- `cursor_ts` and `cursor_id` stay, at the latest time delivered: an earlier version of the server,
-- beside this one during an update or after it was put back, goes on from there.
ALTER TABLE p_logs.drains ADD COLUMN IF NOT EXISTS last_xid xid8;
ALTER TABLE p_logs.drains ALTER COLUMN last_xid SET DEFAULT pg_snapshot_xmin(pg_current_snapshot());
ALTER TABLE p_logs.drains ADD COLUMN IF NOT EXISTS last_ts TIMESTAMPTZ;
ALTER TABLE p_logs.drains ADD COLUMN IF NOT EXISTS last_id TEXT;
