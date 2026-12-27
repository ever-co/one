-- Spec 030 / H09 decision 20: the version a variable's value has in its backend, written with the
-- row, so a release pins what the row says (not whatever the backend holds by then) and a
-- resolution asks no backend. NULL for plain values, for backends without versions, and for rows
-- written before this column (the resolver then asks the backend). Expand only.
ALTER TABLE p_secrets.variables ADD COLUMN IF NOT EXISTS value_version TEXT;
