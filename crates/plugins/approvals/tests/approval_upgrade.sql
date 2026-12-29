-- Run in a new disposable PostgreSQL database using psql -v ON_ERROR_STOP=1.
-- This fixture retains the data for inspection.
CREATE SCHEMA p_approvals;
\ir ../migrations/20261114180000_rules.sql
\ir ../migrations/20261115090000_requests.sql
\ir ../migrations/20261115150000_overrides.sql

INSERT INTO p_approvals.requests (id, workspace_id, environment_id, action, subject,
                                  required, state, expires_at)
    SELECT 'apr_' || s, 'ws_1', 'env_1', 'resources.delete', 'res_' || s,
           1, s, now() + interval '1 day'
    FROM unnest(ARRAY['pending','approved','canceled']) AS s;
INSERT INTO p_approvals.decisions (request_id, approver, decision)
VALUES ('apr_approved', 'acc_1', 'approve');

\ir ../migrations/20261229041000_questions.sql
\ir ../migrations/20261229041000_questions.sql

-- The old writer has no new columns and still sees a single decision.
INSERT INTO p_approvals.decisions (request_id, approver, decision)
VALUES ('apr_approved', 'acc_1', 'reject') ON CONFLICT DO NOTHING;
INSERT INTO p_approvals.requests (id, workspace_id, environment_id, action, subject, required, expires_at)
VALUES ('apr_after', 'ws_1', 'env_1', 'resources.delete', 'res_after', 1, now() + interval '1 day');
DO $check$
BEGIN
    IF (SELECT count(*) FROM p_approvals.requests
        WHERE kind = 'environment.action' AND version = 1 AND NOT session_only
        AND (id = 'apr_' || state OR (id = 'apr_after' AND state = 'pending'))) <> 4 THEN
        RAISE EXCEPTION 'legacy requests changed';
    END IF;
    IF (SELECT count(*) FROM p_approvals.decisions) <> 1 OR NOT EXISTS
        (SELECT 1 FROM p_approvals.decisions WHERE decision = 'approve'
         AND version = 1 AND NOT browser_verified) THEN
        RAISE EXCEPTION 'legacy decisions changed';
    END IF;
END
$check$;
