-- What a scan newly notes on an item (spec 080): `noted`, a note at warning or
-- critical that the item did not carry at its last scan (or carries at a higher level), or a
-- certificate's note whose stage stepped down. Its `changed` names the note's code. Expand only:
-- the check now also allows `noted`, and every row written before is one of the four kinds it
-- allowed. `NOT VALID`: the table's exclusive lock is held only to swap the
-- check, not to read up to 90 days of rows while scans and history reads wait; new writes are
-- checked as usual. The next migration validates the rows already there, in a transaction of its
-- own (each migration is one), under a lock that lets them go on.
ALTER TABLE p_discovery.item_events DROP CONSTRAINT IF EXISTS item_events_kind_check;
ALTER TABLE p_discovery.item_events ADD CONSTRAINT item_events_kind_check
    CHECK (kind IN ('found', 'changed', 'gone', 'back', 'noted')) NOT VALID;
