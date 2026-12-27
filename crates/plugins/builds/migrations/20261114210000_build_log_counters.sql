-- The log's counters (spec 032 / H11 decision 22): what the head and the tail hold, so keeping a
-- batch of lines reads one row and drops tail lines by ranges of the primary key, instead of
-- scanning every kept line on every batch (a 60,000-line log held one statement for minutes).

ALTER TABLE p_builds.builds
    ADD COLUMN IF NOT EXISTS log_head_lines BIGINT NOT NULL DEFAULT 0,  -- head lines kept (1 to this)
    ADD COLUMN IF NOT EXISTS log_head_bytes BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS log_tail_from  BIGINT NOT NULL DEFAULT 0,  -- the oldest kept tail line (0: none)
    ADD COLUMN IF NOT EXISTS log_tail_bytes BIGINT NOT NULL DEFAULT 0;

-- The builds kept before: their counters from their lines.
UPDATE p_builds.builds b
   SET log_head_lines = k.head_lines,
       log_head_bytes = k.head_bytes,
       log_tail_from  = k.tail_from,
       log_tail_bytes = k.tail_bytes
  FROM (SELECT build_id,
               count(*) FILTER (WHERE part = 'head') AS head_lines,
               COALESCE(sum(octet_length(line)) FILTER (WHERE part = 'head'), 0) AS head_bytes,
               COALESCE(min(seq) FILTER (WHERE part = 'tail'), 0) AS tail_from,
               COALESCE(sum(octet_length(line)) FILTER (WHERE part = 'tail'), 0) AS tail_bytes
          FROM p_builds.log_lines
         GROUP BY build_id) k
 WHERE k.build_id = b.id;
