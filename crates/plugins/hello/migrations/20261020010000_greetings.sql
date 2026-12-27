-- The reference plugin's one table. The schema (p_hello) is created by the migrator.
CREATE TABLE IF NOT EXISTS p_hello.greetings (
    id         BIGSERIAL   PRIMARY KEY,
    name       TEXT        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 64),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
