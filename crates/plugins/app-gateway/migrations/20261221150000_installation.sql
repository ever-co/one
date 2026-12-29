-- Spec 088 / H67, T16 part 3: the id this installation of One writes gateways' documents as (S2 section 5
-- `owner`, decision 30), `cp_` and a random id. Made once, at first need, and kept: a restore of the
-- database keeps it, so the gateways still know their owner; a new One is a new owner.
CREATE TABLE IF NOT EXISTS p_app_gateway.installation (
    one         BOOLEAN     PRIMARY KEY DEFAULT true CHECK (one),   -- one row only
    owner       TEXT        NOT NULL,                              -- cp_…
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
