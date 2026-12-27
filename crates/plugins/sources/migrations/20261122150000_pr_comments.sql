-- Spec 033 / H12: the one marked comment each project's preview keeps on a pull request, so
-- the next feedback edits it in place (`upsert_pr_comment`'s known ref).
CREATE TABLE IF NOT EXISTS p_sources.pr_comments (
    project_id  TEXT        NOT NULL,
    host        TEXT        NOT NULL,
    repo        TEXT        NOT NULL,
    number      BIGINT      NOT NULL,
    comment_ref TEXT        NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, host, repo, number)
);
