-- Preserve the existing upload reservation and all earlier receipts. An
-- uncertain change still blocks the script, including after a worker restart.
ALTER TABLE p_edge_cloud.uploads
    ADD COLUMN traffic TEXT CHECK (traffic IN
        ('staging','stage_reply','tested','activating','live_reply','healthy','settled')),
    ADD COLUMN staged TEXT,
    ADD COLUMN live TEXT,
    ADD COLUMN settled_at BIGINT,
    ADD CHECK (traffic IS NULL OR state = 'verified'),
    ADD CHECK (traffic IS NULL OR traffic IN ('staging','stage_reply') OR staged IS NOT NULL),
    ADD CHECK (traffic IS NULL OR traffic NOT IN ('healthy','settled') OR live IS NOT NULL),
    ADD CHECK ((traffic IS NOT DISTINCT FROM 'settled') = (settled_at IS NOT NULL));

CREATE UNIQUE INDEX uploads_one_open_change
    ON p_edge_cloud.uploads(provider, account_id, script)
    WHERE settled_at IS NULL;
DROP INDEX p_edge_cloud.uploads_one_unsettled;
