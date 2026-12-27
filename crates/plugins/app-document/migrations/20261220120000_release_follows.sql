-- The document in force follows the release (spec 089 / H68 decision 6): it is that of the commit
-- the running release was built from, one per resource, whatever the ref. A row is one resource,
-- commit and path; `ref` stays as the ref first pushed to. A document read without errors and not
-- (yet) released is `clean`. Before this migration nothing writes the table, so the new key
-- cannot meet two rows.
ALTER TABLE p_app_document.documents DROP CONSTRAINT IF EXISTS documents_pkey;
ALTER TABLE p_app_document.documents
    ADD CONSTRAINT documents_pkey PRIMARY KEY (resource_id, commit_sha, path);

ALTER TABLE p_app_document.documents DROP CONSTRAINT IF EXISTS documents_state_check;
ALTER TABLE p_app_document.documents
    ADD CONSTRAINT documents_state_check
    CHECK (state IN ('in_force', 'superseded', 'clean', 'errors', 'ignored'));


DROP INDEX IF EXISTS p_app_document.documents_in_force;
CREATE UNIQUE INDEX IF NOT EXISTS documents_in_force
    ON p_app_document.documents (resource_id) WHERE state = 'in_force';

-- The `seq` of the last `deployment.released` event followed for each resource (its topic's order
-- is the release pointer's), whatever it put in force: nothing, for a release from no commit or of
-- a commit with no document. So an older event moves nothing, whichever release came after it.
CREATE TABLE IF NOT EXISTS p_app_document.followed (
    resource_id TEXT PRIMARY KEY,
    seq         BIGINT NOT NULL
);
