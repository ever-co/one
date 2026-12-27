-- The search index: platform metadata only (never repository content), one row per searchable
-- thing per workspace, with the permission a reader needs.
CREATE TABLE IF NOT EXISTS p_search.documents (
    workspace_id TEXT        NOT NULL,
    kind         TEXT        NOT NULL,
    ref_id       TEXT        NOT NULL,
    project_id   TEXT,
    title        TEXT        NOT NULL,
    subtitle     TEXT        NOT NULL DEFAULT '',
    href         TEXT        NOT NULL,
    permission   TEXT        NOT NULL,
    tsv          TSVECTOR    GENERATED ALWAYS AS
                     (to_tsvector('simple', title || ' ' || subtitle)) STORED,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, kind, ref_id)
);
CREATE INDEX IF NOT EXISTS documents_tsv ON p_search.documents USING GIN (tsv);
CREATE INDEX IF NOT EXISTS documents_project ON p_search.documents (workspace_id, project_id);
