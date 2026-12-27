-- The check `item_events_noted` added `NOT VALID`, validated over the rows
-- already there. `VALIDATE CONSTRAINT` takes a SHARE UPDATE EXCLUSIVE lock, so scans keep writing
-- and history reads keep reading while it runs. It is a migration of its own because each
-- migration runs in one transaction: in the same one, the exclusive lock taken to swap the check
-- would be held through the validation.
ALTER TABLE p_discovery.item_events VALIDATE CONSTRAINT item_events_kind_check;
