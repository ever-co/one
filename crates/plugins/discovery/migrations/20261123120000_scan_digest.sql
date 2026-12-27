-- The "unchanged" short answer (spec 080 decision 13). `digest`: the digest of what a scan stored
-- (`Inventory::digest`: each item's key, fingerprint, probe and notes), sent with the place's next
-- scan so the place may answer "unchanged" instead of the items. `unchanged`: the place answered
-- so, and the scan touched the stored items without reading them again. A digest is a change
-- detector over facts the plugin already stores, never a value from the place. Expand only: NULL
-- and false for every scan made before.
ALTER TABLE p_discovery.scans ADD COLUMN IF NOT EXISTS digest TEXT;
ALTER TABLE p_discovery.scans ADD COLUMN IF NOT EXISTS unchanged BOOLEAN NOT NULL DEFAULT false;
