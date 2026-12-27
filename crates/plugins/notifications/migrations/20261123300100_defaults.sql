-- Spec 038 / H17 decision 15: a team's default rules are made once, the first time a notice is
-- routed for it (no event marks a team's creation). This row says they were, so a default rule
-- someone deleted is never made again.
CREATE TABLE IF NOT EXISTS p_notifications.defaults_created (
    workspace_id  TEXT        PRIMARY KEY,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
