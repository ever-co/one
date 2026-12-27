-- The request key a program was started under (spec 082 / H61): an action that starts a
-- program for a request key (a workflow step's `<run>:<step>:<attempt>`) records it, so the
-- program can be found again, read-only, when the answer that named it was lost.
--
-- `request_by` is whose key it is: the run, for a workflow (`run:wfr_…`), or the account for a
-- person (`account:acc_…`). A key is looked up only in its workspace and only for whoever it
-- belongs to, so nobody learns of another's program by guessing a key.
ALTER TABLE one_program ADD COLUMN IF NOT EXISTS request_key TEXT;
ALTER TABLE one_program ADD COLUMN IF NOT EXISTS request_by TEXT;

-- One program per key, per workspace and requester.
CREATE UNIQUE INDEX IF NOT EXISTS one_program_request ON one_program (workspace_id, request_by, request_key)
    WHERE request_key IS NOT NULL;
