-- The App document of an app without a repository, kept in One (spec 089 / H68 decision 29,
-- plan §1): every version is kept, the newest is the document. A version is written once: two
-- writers of the same next version meet at the key, and the second makes its change again on the
-- new text. `workspace_id` scopes every read to the resource's workspace, and the key holds it, so
-- one workspace's version never stands in another's way.
CREATE TABLE IF NOT EXISTS p_app_document.inline (
    workspace_id TEXT        NOT NULL,
    resource_id  TEXT        NOT NULL,
    version      INT         NOT NULL CHECK (version > 0),
    body         TEXT        NOT NULL,
    hash         TEXT        NOT NULL,
    author       TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, resource_id, version)
);
