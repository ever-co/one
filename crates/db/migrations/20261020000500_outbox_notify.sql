-- Live fan-out: every committed outbox row is announced on channel `one_outbox` with its id.
-- NOTIFY is transactional — it is delivered only after the inserting transaction commits, in
-- commit order — so every serving process can LISTEN and publish to its own SSE subscribers
-- without polling and without ever seeing an uncommitted row.
CREATE OR REPLACE FUNCTION one_outbox_notify() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('one_outbox', NEW.id);
    RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS one_outbox_notify ON one_outbox;
CREATE TRIGGER one_outbox_notify AFTER INSERT ON one_outbox
    FOR EACH ROW EXECUTE FUNCTION one_outbox_notify();
