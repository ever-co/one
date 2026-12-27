-- Each site's runtime ships its logs to `POST /v1/logs/ingest` with a token of its own (spec 003),
-- minted once through the logs plugin and kept here sealed like the site's other tokens (AAD
-- `hosting:<project>:<env><ref>:logs`). NULL until the site is first applied.
ALTER TABLE p_hosting.sites ADD COLUMN IF NOT EXISTS logs_token TEXT;
