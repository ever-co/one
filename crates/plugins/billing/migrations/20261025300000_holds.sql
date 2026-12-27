-- Staff holds (spec 006 decision 8): a held team starts no new work until released. The reason
-- is for staff; the team is told to contact support.
CREATE TABLE IF NOT EXISTS p_billing.holds (
    workspace_id TEXT        PRIMARY KEY REFERENCES one_workspaces(id) ON DELETE CASCADE,
    reason       TEXT        NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 500),
    placed_by    TEXT        NOT NULL,
    placed_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
