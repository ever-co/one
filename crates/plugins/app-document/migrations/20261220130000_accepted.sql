-- A person accepts a document of a newer version (spec 089 / H68 decision 5): the row is
-- `accepted` until the release of its commit runs and puts it in force. `pushed_by` is the newest
-- push of the commit (its event id, which sorts by when it was written): an accept never takes
-- the app back to a commit older than the one in force.
ALTER TABLE p_app_document.documents DROP CONSTRAINT IF EXISTS documents_state_check;
ALTER TABLE p_app_document.documents
    ADD CONSTRAINT documents_state_check
    CHECK (state IN ('in_force', 'superseded', 'clean', 'accepted', 'errors', 'ignored'));

ALTER TABLE p_app_document.documents ADD COLUMN IF NOT EXISTS pushed_by TEXT;
