-- Running builds well (spec 032 / H11 decisions 18, 20, 22): reuse by fingerprint, the log a
-- build keeps (head and a rolling tail), and what a run was asked.

ALTER TABLE p_builds.builds
    ADD COLUMN IF NOT EXISTS log_lines     BIGINT  NOT NULL DEFAULT 0,  -- lines the builder printed
    ADD COLUMN IF NOT EXISTS log_bytes     BIGINT  NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS log_dropped   BIGINT  NOT NULL DEFAULT 0,  -- lines between head and tail, not kept
    ADD COLUMN IF NOT EXISTS force_rebuild BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS no_cache      BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS debug         BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS timeout_secs  INTEGER NOT NULL DEFAULT 1800;

-- A succeeded build another build of the same inputs may reuse.
CREATE INDEX IF NOT EXISTS builds_fingerprint
    ON p_builds.builds (resource_id, fingerprint) WHERE status = 'succeeded';

-- The log a build keeps, redacted: the first lines (`head`) and the latest ones (`tail`, rolling),
-- with one `marker` line between when lines were dropped. `seq` is the line's number in the
-- builder's output (the marker takes the number of the first dropped line).
CREATE TABLE IF NOT EXISTS p_builds.log_lines (
    build_id TEXT    NOT NULL,
    seq      BIGINT  NOT NULL,
    part     TEXT    NOT NULL CHECK (part IN ('head', 'tail', 'marker')),
    line     TEXT    NOT NULL,
    PRIMARY KEY (build_id, seq)
);
