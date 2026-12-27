-- The audit log: who did what, when, why, in which workspace, and how to undo it.
--
-- Append-only by convention AND by privilege: the application role is never granted UPDATE or
-- DELETE on this table in production (the grant lives in deploy/), and no code path issues either.

CREATE TABLE IF NOT EXISTS one_audit (
    id            TEXT        PRIMARY KEY,
    at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    workspace_id  TEXT,
    -- The principal as JSON ({"kind":"account",...}); the assistant is recorded as itself.
    actor         JSONB       NOT NULL,
    -- `{plugin}.{verb}`, e.g. `teams.member_removed`.
    action        TEXT        NOT NULL,
    -- What was acted on, e.g. `member:01J9…`.
    target        TEXT,
    -- Why, when the caller has a reason (a typed confirmation, an assistant prompt summary).
    reason        TEXT,
    -- The inverse action, when one exists, so the log can say how to undo.
    undo          JSONB,
    -- Facts about the change. Never secret values, never file contents.
    data          JSONB       NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX IF NOT EXISTS one_audit_workspace_at ON one_audit (workspace_id, at DESC);
CREATE INDEX IF NOT EXISTS one_audit_action ON one_audit (action);
