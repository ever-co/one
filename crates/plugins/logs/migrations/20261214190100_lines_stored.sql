-- A workspace's lines in the order they were stored, for its log drains: only those with a body,
-- the only ones a drain sends, and none from before `xid`, so it starts empty on every partition.
--
-- A migration of its own: each runs in one transaction, and in the one before, its exclusive lock
-- would be held through the scan. This one holds new lines for as long as it reads the partitions
-- through once. An installation with very many lines builds it beforehand: it runs the two
-- statements of `lines_xid`, then for each partition (`lines_c7`, `_c14`, `_c30`, `_c90`, `_c365`)
--   CREATE INDEX CONCURRENTLY ON p_logs.lines_c7 (workspace_id, xid, ts, id)
--       WHERE message IS NOT NULL AND xid IS NOT NULL;
-- and this statement then only attaches them.
CREATE INDEX IF NOT EXISTS lines_stored ON p_logs.lines (workspace_id, xid, ts, id)
    WHERE message IS NOT NULL AND xid IS NOT NULL;
