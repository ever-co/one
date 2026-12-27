-- The audit log is append-only by the database itself, not only by convention and privilege
-- (security walkthrough T6): no role, the application's included, can change or remove an entry.
CREATE OR REPLACE FUNCTION one_audit_immutable() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'one_audit is append-only: % is not permitted', TG_OP
        USING ERRCODE = 'insufficient_privilege';
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS one_audit_immutable ON one_audit;
CREATE TRIGGER one_audit_immutable
    BEFORE UPDATE OR DELETE ON one_audit
    FOR EACH ROW EXECUTE FUNCTION one_audit_immutable();

DROP TRIGGER IF EXISTS one_audit_no_truncate ON one_audit;
CREATE TRIGGER one_audit_no_truncate
    BEFORE TRUNCATE ON one_audit
    FOR EACH STATEMENT EXECUTE FUNCTION one_audit_immutable();
